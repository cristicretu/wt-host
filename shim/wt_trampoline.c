/*
 * wt_trampoline.c — Non-SIP PATH trampoline for preserving DYLD_INSERT_LIBRARIES
 * across macOS SIP-protected shells (/bin/sh, /usr/bin/env).
 *
 * How it works:
 *   When wt-host launches a dev command (e.g. `pnpm dev` -> `/bin/sh` -> `#!/usr/bin/env node`),
 *   macOS SIP strips `DYLD_INSERT_LIBRARIES` whenever `/bin/sh` or `/usr/bin/env` executes,
 *   but preserves `WT_SHIM_DYLIB`, `WT_PORT_MAP`, and `PATH`.
 *
 *   wt-host places symlinks to this tiny non-SIP binary (e.g. `node`, `bun`, `python3`, `ruby`)
 *   at the front of `PATH` inside a session directory (`WT_TRAMPOLINE_DIR`).
 *   When invoked as `node ...`, this binary:
 *     1. Reads `WT_SHIM_DYLIB` and restores `DYLD_INSERT_LIBRARIES` (macOS) / `LD_PRELOAD` (Linux).
 *     2. Searches `PATH` skipping `WT_TRAMPOLINE_DIR` to locate the real `node` binary.
 *     3. `execv()`s the real binary with identical argv & restored env (<0.2ms overhead).
 */

#if !defined(__APPLE__)
#define _GNU_SOURCE
#endif

#include <errno.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static const char *basename_of(const char *path) {
    const char *slash = strrchr(path, '/');
    return slash ? slash + 1 : path;
}

static int is_executable_file(const char *path) {
    struct stat st;
    if (stat(path, &st) != 0) return 0;
    if (!S_ISREG(st.st_mode)) return 0;
    return access(path, X_OK) == 0;
}

int main(int argc, char **argv) {
    if (argc < 1) return 127;

    const char *prog = basename_of(argv[0]);
    const char *tramp_dir = getenv("WT_TRAMPOLINE_DIR");
    const char *shim = getenv("WT_SHIM_DYLIB");

    if (shim && shim[0] != '\0') {
#if defined(__APPLE__)
        const char *existing = getenv("DYLD_INSERT_LIBRARIES");
        if (!existing || strstr(existing, shim) == NULL) {
            if (existing && existing[0] != '\0') {
                char buf[PATH_MAX * 2];
                snprintf(buf, sizeof(buf), "%s:%s", shim, existing);
                setenv("DYLD_INSERT_LIBRARIES", buf, 1);
            } else {
                setenv("DYLD_INSERT_LIBRARIES", shim, 1);
            }
        }
#else
        const char *existing = getenv("LD_PRELOAD");
        if (!existing || strstr(existing, shim) == NULL) {
            if (existing && existing[0] != '\0') {
                char buf[PATH_MAX * 2];
                snprintf(buf, sizeof(buf), "%s:%s", shim, existing);
                setenv("LD_PRELOAD", buf, 1);
            } else {
                setenv("LD_PRELOAD", shim, 1);
            }
        }
#endif
    }

    const char *path_env = getenv("PATH");
    if (!path_env) path_env = "/usr/local/bin:/usr/bin:/bin";

    char real_self[PATH_MAX];
    int have_self = (realpath(argv[0], real_self) != NULL);

    char *path_copy = strdup(path_env);
    if (!path_copy) return 127;

    char candidate[PATH_MAX];
    char real_cand[PATH_MAX];
    char *saveptr = NULL;
    for (char *dir = strtok_r(path_copy, ":", &saveptr); dir != NULL; dir = strtok_r(NULL, ":", &saveptr)) {
        if (dir[0] == '\0') continue;
        if (tramp_dir && strcmp(dir, tramp_dir) == 0) continue;

        int n = snprintf(candidate, sizeof(candidate), "%s/%s", dir, prog);
        if (n <= 0 || (size_t)n >= sizeof(candidate)) continue;
        if (!is_executable_file(candidate)) continue;

        if (have_self && realpath(candidate, real_cand) != NULL) {
            if (strcmp(real_self, real_cand) == 0) continue;
        }

        free(path_copy);
        execv(candidate, argv);
        fprintf(stderr, "[wt-trampoline] execv(%s) failed: %s\n", candidate, strerror(errno));
        return 126;
    }

    free(path_copy);
    fprintf(stderr, "[wt-trampoline] could not find real '%s' in PATH\n", prog);
    return 127;
}
