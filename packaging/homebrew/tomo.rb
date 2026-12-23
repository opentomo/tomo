class Tomo < Formula
  desc "Open Medical Imaging Lakehouse powered by Rust and Lance v2.2 (DICOMweb + DIMSE)"
  homepage "https://opentomo.github.io/tomo/"
  version "0.25.0"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "ae27cbe465a2ac53997b74e14f64493670aa57f0aed09a9b2c4432401ad7d21a"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "203d8bf780977b9b4b9a7dbd267a1da31552f3b634313bf39be0c7f34053f32d"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "b2b6622865bd61a9738c2a2ce7591e01c57c9236fb7d2284b6f9d74c8c583cc3"
    end
    on_intel do
      url "https://github.com/opentomo/tomo/releases/download/v#{version}/tomo-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "cdb90422af0fabd1b4ca5755dbf3093789f46d66cd5b8c31fa05afe8a7e1b13b"
    end
  end

  def install
    bin.install "tomo"
  end

  test do
    assert_match "tomo ", shell_output("#{bin}/tomo --version")
  end
end
