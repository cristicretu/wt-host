/*
 * wt_shim.c — Transparent socket port virtualization interposer for wt-host.
 *
 * macOS: injected via DYLD_INSERT_LIBRARIES using __DATA,__interpose.
 * Linux: injected via LD_PRELOAD using dlsym(RTLD_NEXT, ...).
 *
 * Environment variables:
 *   WT_PORT_MAP="3000=41001,42069=41002"  Virtual->real port mappings (up to 64).
 *   WT_SHIM_VERBOSE=1                     Optional diagnostic logging to stderr.
 *
 * Guarantees:
 *   - Zero heap allocation (lock-free fixed tables), async-signal/dyld-init safe.
 *   - Supports IPv4 (127.0.0.0/8, 0.0.0.0), IPv6 (::1, ::, ::ffff:127.x.x.x).
 *   - Intercepts bind, connect, connectx (macOS), getsockname, getpeername,
 *     close, dup, dup2 so both Node.js (libuv) and Bun work transparently.
 */

#if !defined(__APPLE__)
#define _GNU_SOURCE
#endif

#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <unistd.h>

#if !defined(__APPLE__)
#include <dlfcn.h>
#endif

#define WT_MAX_MAPPINGS 64
#define WT_MAX_FDS 65536

typedef struct {
    uint16_t virt_port;
    uint16_t real_port;
} wt_port_pair_t;

static wt_port_pair_t g_mappings[WT_MAX_MAPPINGS];
static int g_mapping_count = 0;
static int g_verbose = 0;
static _Atomic int g_init_state = 0; /* 0=uninit, 1=initing, 2=ready */

/* Packed (virt_port << 16) | real_port per fd. 0 means unmapped. */
static _Atomic uint32_t g_fd_bind_map[WT_MAX_FDS];
static _Atomic uint32_t g_fd_peer_map[WT_MAX_FDS];

static inline uint32_t pack_ports(uint16_t virt_p, uint16_t real_p) {
    return (((uint32_t)virt_p) << 16) | ((uint32_t)real_p);
}

static inline uint16_t unpack_virt(uint32_t v) {
    return (uint16_t)(v >> 16);
}

static void wt_init_once(void) {
    int state = atomic_load_explicit(&g_init_state, memory_order_acquire);
    if (state == 2) return;

    int expected = 0;
    if (!atomic_compare_exchange_strong_explicit(
            &g_init_state, &expected, 1, memory_order_acq_rel, memory_order_acquire)) {
        while (atomic_load_explicit(&g_init_state, memory_order_acquire) != 2) {
            /* spin briefly while another thread parses WT_PORT_MAP */
        }
        return;
    }

    const char *verbose = getenv("WT_SHIM_VERBOSE");
    if (verbose && verbose[0] == '1') {
        g_verbose = 1;
    }

    const char *env = getenv("WT_PORT_MAP");
    if (env && env[0] != '\0') {
        const char *p = env;
        while (*p && g_mapping_count < WT_MAX_MAPPINGS) {
            while (*p == ' ' || *p == ',' || *p == ';') p++;
            if (!*p) break;

            char *eq = NULL;
            unsigned long v = strtoul(p, &eq, 10);
            if (!eq || *eq != '=') {
                while (*p && *p != ',' && *p != ';') p++;
                continue;
            }
            char *end = NULL;
            unsigned long r = strtoul(eq + 1, &end, 10);
            if (v > 0 && v <= 65535 && r <= 65535) {
                g_mappings[g_mapping_count].virt_port = (uint16_t)v;
                g_mappings[g_mapping_count].real_port = (uint16_t)r;
                g_mapping_count++;
            }
            p = end ? end : eq + 1;
            while (*p && *p != ',' && *p != ';') p++;
        }
    }

    atomic_store_explicit(&g_init_state, 2, memory_order_release);
}

static bool wt_lookup_port(uint16_t virt_port, uint16_t *out_real) {
    wt_init_once();
    for (int i = 0; i < g_mapping_count; i++) {
        if (g_mappings[i].virt_port == virt_port) {
            *out_real = g_mappings[i].real_port;
            return true;
        }
    }
    return false;
}

static bool is_loopback_v4(const struct in_addr *addr) {
    uint32_t host = ntohl(addr->s_addr);
    /* 127.0.0.0/8 or 0.0.0.0 (connect to INADDR_ANY targets localhost on macOS/Linux) */
    return ((host & 0xFF000000u) == 0x7F000000u) || (host == 0u);
}

static bool is_loopback_v6(const struct in6_addr *addr) {
    if (IN6_IS_ADDR_LOOPBACK(addr) || IN6_IS_ADDR_UNSPECIFIED(addr)) {
        return true;
    }
    if (IN6_IS_ADDR_V4MAPPED(addr)) {
        const uint8_t *b = addr->s6_addr;
        /* ::ffff:127.x.x.x or ::ffff:0.0.0.0 */
        return (b[12] == 127) || (b[12] == 0 && b[13] == 0 && b[14] == 0 && b[15] == 0);
    }
    return false;
}

/* Rewrites port on a copy of sockaddr if it matches WT_PORT_MAP.
 * If loopback_only is true, only rewrites loopback/unspecified addresses. */
static bool maybe_rewrite_addr(
    const struct sockaddr *src,
    socklen_t srclen,
    struct sockaddr_storage *dst,
    bool loopback_only,
    uint16_t *out_virt,
    uint16_t *out_real
) {
    if (!src) return false;

    if (src->sa_family == AF_INET && srclen >= (socklen_t)sizeof(struct sockaddr_in)) {
        const struct sockaddr_in *sin = (const struct sockaddr_in *)src;
        if (loopback_only && !is_loopback_v4(&sin->sin_addr)) return false;
        uint16_t vport = ntohs(sin->sin_port);
        uint16_t rport = 0;
        if (!wt_lookup_port(vport, &rport)) return false;

        memcpy(dst, sin, sizeof(struct sockaddr_in));
        ((struct sockaddr_in *)dst)->sin_port = htons(rport);
        if (out_virt) *out_virt = vport;
        if (out_real) *out_real = rport;
        return true;
    }

    if (src->sa_family == AF_INET6 && srclen >= (socklen_t)sizeof(struct sockaddr_in6)) {
        const struct sockaddr_in6 *sin6 = (const struct sockaddr_in6 *)src;
        if (loopback_only && !is_loopback_v6(&sin6->sin6_addr)) return false;
        uint16_t vport = ntohs(sin6->sin6_port);
        uint16_t rport = 0;
        if (!wt_lookup_port(vport, &rport)) return false;

        memcpy(dst, sin6, sizeof(struct sockaddr_in6));
        ((struct sockaddr_in6 *)dst)->sin6_port = htons(rport);
        if (out_virt) *out_virt = vport;
        if (out_real) *out_real = rport;
        return true;
    }

    return false;
}

static void spoof_port_in_addr(struct sockaddr *addr, socklen_t addrlen, uint16_t virt_port) {
    if (!addr || virt_port == 0) return;
    if (addr->sa_family == AF_INET && addrlen >= (socklen_t)sizeof(struct sockaddr_in)) {
        ((struct sockaddr_in *)addr)->sin_port = htons(virt_port);
    } else if (addr->sa_family == AF_INET6 && addrlen >= (socklen_t)sizeof(struct sockaddr_in6)) {
        ((struct sockaddr_in6 *)addr)->sin6_port = htons(virt_port);
    }
}

static void record_bind(int fd, uint16_t virt_port, uint16_t real_port) {
    if (fd >= 0 && fd < WT_MAX_FDS) {
        atomic_store_explicit(&g_fd_bind_map[fd], pack_ports(virt_port, real_port), memory_order_release);
    }
}

static void record_peer(int fd, uint16_t virt_port, uint16_t real_port) {
    if (fd >= 0 && fd < WT_MAX_FDS) {
        atomic_store_explicit(&g_fd_peer_map[fd], pack_ports(virt_port, real_port), memory_order_release);
    }
}

static void clear_fd(int fd) {
    if (fd >= 0 && fd < WT_MAX_FDS) {
        atomic_store_explicit(&g_fd_bind_map[fd], 0, memory_order_release);
        atomic_store_explicit(&g_fd_peer_map[fd], 0, memory_order_release);
    }
}

static void copy_fd(int oldfd, int newfd) {
    if (oldfd >= 0 && oldfd < WT_MAX_FDS && newfd >= 0 && newfd < WT_MAX_FDS) {
        uint32_t b = atomic_load_explicit(&g_fd_bind_map[oldfd], memory_order_acquire);
        uint32_t p = atomic_load_explicit(&g_fd_peer_map[oldfd], memory_order_acquire);
        atomic_store_explicit(&g_fd_bind_map[newfd], b, memory_order_release);
        atomic_store_explicit(&g_fd_peer_map[newfd], p, memory_order_release);
    }
}

/* ==================== Real function resolution ==================== */

#if defined(__APPLE__)
#define REAL_BIND bind
#define REAL_CONNECT connect
#define REAL_CONNECTX connectx
#define REAL_GETSOCKNAME getsockname
#define REAL_GETPEERNAME getpeername
#define REAL_CLOSE close
#define REAL_DUP dup
#define REAL_DUP2 dup2
#define HOOK_PREFIX(name) wt_hook_##name
#else
static int (*real_bind_fn)(int, const struct sockaddr *, socklen_t) = NULL;
static int (*real_connect_fn)(int, const struct sockaddr *, socklen_t) = NULL;
static int (*real_getsockname_fn)(int, struct sockaddr *, socklen_t *) = NULL;
static int (*real_getpeername_fn)(int, struct sockaddr *, socklen_t *) = NULL;
static int (*real_close_fn)(int) = NULL;
static int (*real_dup_fn)(int) = NULL;
static int (*real_dup2_fn)(int, int) = NULL;

static void ensure_real_fns(void) {
    if (!real_bind_fn) real_bind_fn = dlsym(RTLD_NEXT, "bind");
    if (!real_connect_fn) real_connect_fn = dlsym(RTLD_NEXT, "connect");
    if (!real_getsockname_fn) real_getsockname_fn = dlsym(RTLD_NEXT, "getsockname");
    if (!real_getpeername_fn) real_getpeername_fn = dlsym(RTLD_NEXT, "getpeername");
    if (!real_close_fn) real_close_fn = dlsym(RTLD_NEXT, "close");
    if (!real_dup_fn) real_dup_fn = dlsym(RTLD_NEXT, "dup");
    if (!real_dup2_fn) real_dup2_fn = dlsym(RTLD_NEXT, "dup2");
}
#define REAL_BIND (ensure_real_fns(), real_bind_fn)
#define REAL_CONNECT (ensure_real_fns(), real_connect_fn)
#define REAL_GETSOCKNAME (ensure_real_fns(), real_getsockname_fn)
#define REAL_GETPEERNAME (ensure_real_fns(), real_getpeername_fn)
#define REAL_CLOSE (ensure_real_fns(), real_close_fn)
#define REAL_DUP (ensure_real_fns(), real_dup_fn)
#define REAL_DUP2 (ensure_real_fns(), real_dup2_fn)
#define HOOK_PREFIX(name) name
#endif

/* ==================== Interposed socket functions ==================== */

int HOOK_PREFIX(bind)(int sockfd, const struct sockaddr *addr, socklen_t addrlen) {
    struct sockaddr_storage rewritten;
    uint16_t vport = 0, rport = 0;

    if (maybe_rewrite_addr(addr, addrlen, &rewritten, false, &vport, &rport)) {
        int rc = REAL_BIND(sockfd, (const struct sockaddr *)&rewritten, addrlen);
        if (rc == 0) {
            record_bind(sockfd, vport, rport);
            if (g_verbose) {
                fprintf(stderr, "[wt-shim] bind(fd=%d) virtual :%u -> real :%u\n", sockfd, vport, rport);
            }
        }
        return rc;
    }

    return REAL_BIND(sockfd, addr, addrlen);
}

int HOOK_PREFIX(connect)(int sockfd, const struct sockaddr *addr, socklen_t addrlen) {
    struct sockaddr_storage rewritten;
    uint16_t vport = 0, rport = 0;

    if (maybe_rewrite_addr(addr, addrlen, &rewritten, true, &vport, &rport)) {
        record_peer(sockfd, vport, rport);
        if (g_verbose) {
            fprintf(stderr, "[wt-shim] connect(fd=%d) loopback :%u -> :%u\n", sockfd, vport, rport);
        }
        return REAL_CONNECT(sockfd, (const struct sockaddr *)&rewritten, addrlen);
    }

    return REAL_CONNECT(sockfd, addr, addrlen);
}

#if defined(__APPLE__)
int HOOK_PREFIX(connectx)(
    int socket,
    const sa_endpoints_t *endpoints,
    sae_associd_t associd,
    unsigned int flags,
    const struct iovec *iov,
    unsigned int iovcnt,
    size_t *len,
    sae_connid_t *connid
) {
    if (endpoints && endpoints->sae_dstaddr) {
        struct sockaddr_storage rewritten;
        uint16_t vport = 0, rport = 0;
        if (maybe_rewrite_addr(
                endpoints->sae_dstaddr,
                endpoints->sae_dstaddrlen,
                &rewritten,
                true,
                &vport,
                &rport)) {
            sa_endpoints_t ep_copy = *endpoints;
            ep_copy.sae_dstaddr = (const struct sockaddr *)&rewritten;
            record_peer(socket, vport, rport);
            if (g_verbose) {
                fprintf(stderr, "[wt-shim] connectx(fd=%d) loopback :%u -> :%u\n", socket, vport, rport);
            }
            return REAL_CONNECTX(socket, &ep_copy, associd, flags, iov, iovcnt, len, connid);
        }
    }
    return REAL_CONNECTX(socket, endpoints, associd, flags, iov, iovcnt, len, connid);
}
#endif

int HOOK_PREFIX(getsockname)(int sockfd, struct sockaddr *addr, socklen_t *addrlen) {
    int rc = REAL_GETSOCKNAME(sockfd, addr, addrlen);
    if (rc == 0 && sockfd >= 0 && sockfd < WT_MAX_FDS && addr && addrlen) {
        uint32_t packed = atomic_load_explicit(&g_fd_bind_map[sockfd], memory_order_acquire);
        uint16_t vport = unpack_virt(packed);
        if (vport != 0) {
            spoof_port_in_addr(addr, *addrlen, vport);
        }
    }
    return rc;
}

int HOOK_PREFIX(getpeername)(int sockfd, struct sockaddr *addr, socklen_t *addrlen) {
    int rc = REAL_GETPEERNAME(sockfd, addr, addrlen);
    if (rc == 0 && sockfd >= 0 && sockfd < WT_MAX_FDS && addr && addrlen) {
        uint32_t packed = atomic_load_explicit(&g_fd_peer_map[sockfd], memory_order_acquire);
        uint16_t vport = unpack_virt(packed);
        if (vport != 0) {
            spoof_port_in_addr(addr, *addrlen, vport);
        }
    }
    return rc;
}

int HOOK_PREFIX(close)(int fd) {
    clear_fd(fd);
    return REAL_CLOSE(fd);
}

int HOOK_PREFIX(dup)(int oldfd) {
    int newfd = REAL_DUP(oldfd);
    if (newfd >= 0) {
        copy_fd(oldfd, newfd);
    }
    return newfd;
}

int HOOK_PREFIX(dup2)(int oldfd, int newfd) {
    int rc = REAL_DUP2(oldfd, newfd);
    if (rc >= 0) {
        copy_fd(oldfd, newfd);
    }
    return rc;
}

/* ==================== macOS DYLD_INTERPOSE table ==================== */

#if defined(__APPLE__)
#define DYLD_INTERPOSE(_replacement, _replacee)                                 \
    __attribute__((used)) static struct {                                       \
        const void *replacement;                                                \
        const void *replacee;                                                   \
    } _interpose_##_replacee __attribute__((section("__DATA,__interpose"))) = { \
        (const void *)(unsigned long)&_replacement,                             \
        (const void *)(unsigned long)&_replacee                                 \
    };

DYLD_INTERPOSE(wt_hook_bind, bind)
DYLD_INTERPOSE(wt_hook_connect, connect)
DYLD_INTERPOSE(wt_hook_connectx, connectx)
DYLD_INTERPOSE(wt_hook_getsockname, getsockname)
DYLD_INTERPOSE(wt_hook_getpeername, getpeername)
DYLD_INTERPOSE(wt_hook_close, close)
DYLD_INTERPOSE(wt_hook_dup, dup)
DYLD_INTERPOSE(wt_hook_dup2, dup2)
#endif
