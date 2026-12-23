class Tomo < Formula
  desc "Open Medical Imaging Lakehouse powered by Rust and Lance v2.2 (DICOMweb + DIMSE)"
  homepage "https://opentomo.github.io/tomo/"
  version "0.24.1"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "aad39185f277ff16d82450ca448526668fa2535cf4eef048a8ac7e0310ccc084"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "8497cc1c0f428bd3d7109b6a0997d2db195b792385e321c732d04fc16d189a01"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "933ece7225ea73e2e2b298ffbf515c8473d45c10e3891eb385e1c03d3b2ae01b"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "51cf3520645cceaeae67e420dca1604eafb2927878f2f22b4117889ecd203baa"
    end
  end

  def install
    bin.install "tomo"
  end

  test do
    assert_match "tomo (dicom-lance)", shell_output("#{bin}/tomo --version")
  end
end
