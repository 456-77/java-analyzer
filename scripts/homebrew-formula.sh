#!/usr/bin/env bash
# 用 release 已发布的 .gz.sha256 生成 l0ng-ai/homebrew-tap 的 Formula/java-analyzer.rb，输出到 stdout。
# 用法：scripts/homebrew-formula.sh <tag> <含 java-analyzer-<os>-<arch>.gz.sha256 的目录>
set -euo pipefail

tag=$1
dir=$2
base="https://github.com/l0ng-ai/java-analyzer/releases/download/$tag"

sha() {
  local file="$dir/java-analyzer-$1.gz.sha256" sum
  [[ -f "$file" ]] || { echo "missing $file" >&2; exit 1; }
  read -r sum _ < "$file"
  [[ "$sum" =~ ^[0-9a-f]{64}$ ]] || { echo "bad checksum in $file" >&2; exit 1; }
  echo "$sum"
}

macos_arm=$(sha macos-aarch64)
macos_intel=$(sha macos-x86_64)
linux_arm=$(sha linux-aarch64)
linux_intel=$(sha linux-x86_64)

cat <<RUBY
class JavaAnalyzer < Formula
  desc "Java language server written in Rust"
  homepage "https://github.com/l0ng-ai/java-analyzer"
  license "MIT"

  livecheck do
    url :homepage
    strategy :github_latest
  end

  on_macos do
    on_arm do
      url "$base/java-analyzer-macos-aarch64.gz"
      sha256 "$macos_arm"
    end
    on_intel do
      url "$base/java-analyzer-macos-x86_64.gz"
      sha256 "$macos_intel"
    end
  end

  on_linux do
    on_arm do
      url "$base/java-analyzer-linux-aarch64.gz"
      sha256 "$linux_arm"
    end
    on_intel do
      url "$base/java-analyzer-linux-x86_64.gz"
      sha256 "$linux_intel"
    end
  end

  def install
    bin.install "java-analyzer"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/java-analyzer --version")
    (testpath/"Main.java").write("class Main {}\n")
    system bin/"java-analyzer", "parse", testpath/"Main.java"
  end
end
RUBY
