class WtHost < Formula
  desc "Zero-port-collision localhost:3000 dev server router, HTTPS/HTTP2 proxy, MCP server, and cookie-sharing graph for git worktrees"
  homepage "https://github.com/cristicretu/wt-host"
  version "0.1.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/cristicretu/wt-host/releases/download/v#{version}/wt-host-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_ARM64_SHA256"
    end
    on_intel do
      url "https://github.com/cristicretu/wt-host/releases/download/v#{version}/wt-host-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_X64_SHA256"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/cristicretu/wt-host/releases/download/v#{version}/wt-host-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_LINUX_ARM64_SHA256"
    end
    on_intel do
      url "https://github.com/cristicretu/wt-host/releases/download/v#{version}/wt-host-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_LINUX_X64_SHA256"
    end
  end

  def install
    bin.install "wt-host"
  end

  def caveats
    <<~EOS
      Run one-time setup to trust the local HTTPS Root CA, start the background daemon,
      and install the agent skill for Claude Code / Codex / Diri:
        wt-host setup
    EOS
  end

  test do
    assert_match "wt-host", shell_output("#{bin}/wt-host --version")
  end
end
