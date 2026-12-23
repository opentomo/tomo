class Tomo < Formula
  desc "Open Medical Imaging Lakehouse powered by Rust and Lance v2.2 (DICOMweb + DIMSE)"
  homepage "https://opentomo.github.io/tomo/"
  version "0.25.0"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "5334e9a2a6c05dbd0d84a671442cfb32e92c1b1c1c6bab3e0707ac0f47f3f410"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "138aded873be63fc514ea4c076a2f661995534219a940c9ac85f01a5e4b8afb2"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "aefa5511c290dc2db80253a37e5a766b56495e95e99d95ed90081b743dbe2346"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "5e1765e33d9ba922e7a851e6080bbb8db32e54d93857c996d8f06681e2f693d6"
    end
  end

  def install
    bin.install "tomo"
  end

  test do
    assert_match "tomo ", shell_output("#{bin}/tomo --version")
  end
end
