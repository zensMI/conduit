class Conduit < Formula
  desc "Global Meta-MCP Router in Rust with FTS5/fuzzy skill & tool search and lazy-spawning"
  homepage "https://github.com/zensMI/conduit"
  version "1.0.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/zensMI/conduit/releases/download/v#{version}/conduit-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_AARCH64_APPLE_DARWIN_SHA256"
    end
    on_intel do
      url "https://github.com/zensMI/conduit/releases/download/v#{version}/conduit-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_X86_64_APPLE_DARWIN_SHA256"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/zensMI/conduit/releases/download/v#{version}/conduit-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_AARCH64_LINUX_GNU_SHA256"
    end
    on_intel do
      url "https://github.com/zensMI/conduit/releases/download/v#{version}/conduit-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_X86_64_LINUX_GNU_SHA256"
    end
  end

  def install
    bin.install "conduit"
    generate_completions_from_executable(bin/"conduit", "completions")
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/conduit --version")
    output = shell_output("#{bin}/conduit info --json")
    assert_match "mcp_servers_count", output
  end
end
