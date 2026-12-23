"""CPU-only ONNX export CLI for BioMedCLIP/OpenCLIP vision+text models + tokenizer.json."""

from __future__ import annotations

import argparse
import json
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

DEFAULT_BIOMEDCLIP_MODEL = "hf-hub:microsoft/BiomedCLIP-PubMedBERT_256-vit_base_patch16_224"


@dataclass(frozen=True)
class OnnxExportResult:
    vision_model_path: Path
    text_model_path: Path
    tokenizer_path: Path
    quantized: bool


def build_export_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="tomo-export-onnx",
        description=(
            "Export CPU-only ONNX vision/text graphs + HuggingFace tokenizer.json for "
            "`tomo --features onnx` (no GPU required)."
        ),
    )
    parser.add_argument(
        "--model",
        default=DEFAULT_BIOMEDCLIP_MODEL,
        help=f"OpenCLIP / BioMedCLIP model identifier (default: {DEFAULT_BIOMEDCLIP_MODEL})",
    )
    parser.add_argument(
        "--output-dir",
        default="./models/biomedclip-onnx",
        help="Destination directory for vision.onnx, text.onnx, and tokenizer.json",
    )
    parser.add_argument(
        "--image-size",
        type=int,
        default=224,
        help="Square input resolution expected by vision encoder (default: 224)",
    )
    parser.add_argument(
        "--opset",
        type=int,
        default=17,
        help="ONNX opset version >= 17 (default: 17)",
    )
    parser.add_argument(
        "--quantize-int8",
        action="store_true",
        help="Also apply CPU dynamic INT8 weight quantization via onnxruntime.quantization",
    )
    return parser


def _require_export_dependencies() -> tuple[Any, Any]:
    try:
        import open_clip  # type: ignore[import-not-found]
        import torch  # type: ignore[import-not-found]
    except ImportError as exc:
        raise ImportError(
            "CPU ONNX export requires optional dependencies `torch` and `open-clip-torch`. "
            "Install them with: cd examples/pylance-embeddings && uv sync --extra biomedclip"
        ) from exc
    return torch, open_clip


def export_biomedclip_to_onnx(
    model_name: str,
    output_dir: str | Path,
    image_size: int = 224,
    opset: int = 17,
    quantize_int8: bool = False,
) -> OnnxExportResult:
    """Exports an OpenCLIP / BioMedCLIP model into CPU ONNX vision + text graphs + tokenizer.json."""
    if image_size < 16 or image_size > 2048:
        raise ValueError(f"image_size must be in 16..=2048, got {image_size}")
    if opset < 17:
        raise ValueError(f"opset must be >= 17, got {opset}")

    torch, open_clip = _require_export_dependencies()
    out_dir = Path(output_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    model, _ = open_clip.create_model_from_pretrained(model_name, device="cpu")
    model.eval()
    tokenizer_obj = open_clip.get_tokenizer(model_name)

    class _VisionWrapper(torch.nn.Module):
        def __init__(self, inner: Any) -> None:
            super().__init__()
            self.inner = inner

        def forward(self, pixel_values: Any) -> Any:
            return self.inner.encode_image(pixel_values, normalize=True)

    class _TextWrapper(torch.nn.Module):
        def __init__(self, inner: Any) -> None:
            super().__init__()
            self.inner = inner

        def forward(self, input_ids: Any) -> Any:
            return self.inner.encode_text(input_ids, normalize=True)

    vision_path = out_dir / "vision.onnx"
    text_path = out_dir / "text.onnx"
    tok_path = out_dir / "tokenizer.json"

    dummy_image = torch.zeros((1, 3, image_size, image_size), dtype=torch.float32)
    dummy_ids = torch.zeros((1, 77), dtype=torch.long)

    with torch.no_grad():
        torch.onnx.export(
            _VisionWrapper(model),
            (dummy_image,),
            str(vision_path),
            input_names=["pixel_values"],
            output_names=["embedding"],
            dynamic_axes={"pixel_values": {0: "batch"}, "embedding": {0: "batch"}},
            opset_version=opset,
        )
        torch.onnx.export(
            _TextWrapper(model),
            (dummy_ids,),
            str(text_path),
            input_names=["input_ids"],
            output_names=["embedding"],
            dynamic_axes={"input_ids": {0: "batch"}, "embedding": {0: "batch"}},
            opset_version=opset,
        )

    backend_tok = getattr(getattr(tokenizer_obj, "tokenizer", tokenizer_obj), "backend_tokenizer", None)
    if backend_tok is not None and hasattr(backend_tok, "save"):
        backend_tok.save(str(tok_path))
    elif hasattr(tokenizer_obj, "save_pretrained"):
        tokenizer_obj.save_pretrained(str(out_dir))
    elif hasattr(tokenizer_obj, "encoder") and isinstance(tokenizer_obj.encoder, dict):
        tok_path.write_text(json.dumps({"model": {"type": "WordLevel", "vocab": tokenizer_obj.encoder}}))

    if quantize_int8:
        try:
            from onnxruntime.quantization import QuantType, quantize_dynamic  # type: ignore[import-not-found]
        except ImportError as exc:
            raise ImportError(
                "INT8 quantization requires `onnxruntime` installed in the active environment"
            ) from exc
        for p in (vision_path, text_path):
            tmp_q = p.with_suffix(".int8.onnx")
            quantize_dynamic(str(p), str(tmp_q), weight_type=QuantType.QInt8)
            tmp_q.replace(p)

    return OnnxExportResult(
        vision_model_path=vision_path,
        text_model_path=text_path,
        tokenizer_path=tok_path,
        quantized=quantize_int8,
    )


def main(argv: list[str] | None = None) -> int:
    args = build_export_parser().parse_args(argv)
    res = export_biomedclip_to_onnx(
        model_name=args.model,
        output_dir=args.output_dir,
        image_size=args.image_size,
        opset=args.opset,
        quantize_int8=args.quantize_int8,
    )
    sys.stdout.write(
        json.dumps(
            {
                "vision_model_path": str(res.vision_model_path),
                "text_model_path": str(res.text_model_path),
                "tokenizer_path": str(res.tokenizer_path),
                "quantized": res.quantized,
                "cli_example": (
                    f"cargo run --release --features onnx -- "
                    f"--onnx-vision-model {res.vision_model_path} "
                    f"--onnx-text-model {res.text_model_path} "
                    f"--onnx-tokenizer {res.tokenizer_path}"
                ),
            },
            indent=2,
        )
        + "\n"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
