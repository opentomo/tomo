class Tomo < Formula
  desc "Open Medical Imaging Lakehouse powered by Rust and Lance v2.2 (DICOMweb + DIMSE)"
  homepage "https://opentomo.github.io/tomo/"
  version "0.23.0"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "ceb7059014078430d7df810ca134be60982aec3558a880eba337c8de8cbef763"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "117ec0d9f9bb6f0da624a43da6e6b845f3198dfee7de2fb0805bc9a25f06e1ac"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "ece848d808534bf3888c467783044b4bb0f6975bfe75d0ac51bcfc8b4a5f757a"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "915e384be9787f63ff9ad0d7382a638df7e0ddbcedeeacb4d000e8119b9cc19c"
    end
  end

  def install
    bin.install "tomo"
  end

  test do
    assert_match "tomo (dicom-lance)", shell_output("#{bin}/tomo --version")
  end
end
