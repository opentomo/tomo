"""Unit and Rust <-> Python Lance v2.2 Blob V2 interoperability tests."""

from __future__ import annotations

import http.server
import json
import os
import shutil
import socket
import struct
import subprocess
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

import lance
import numpy as np
import pytest

from tomo_embed import (
    EMBEDDING_DIM,
    BioMedClipEmbedder,
    OpenAICompatibleEmbedder,
    RadiomicsEmbedder,
    decode_frame_pixels,
    l2_normalize,
    list_lance_versions,
    load_cohort_manifest,
    open_lance_dataset,
    update_embeddings,
    window_to_uint8,
)

CT_STUDY_UID = "1.2.826.0.1.3680043.10.5432.1001"
CT_SERIES_UID = "1.2.826.0.1.3680043.10.5432.1001.1"
CT_DIM = 192


def _find_tomo_binary() -> Path:
    env_bin = os.environ.get("TOMO_BIN")
    if env_bin:
        candidate = Path(env_bin)
        if candidate.is_file():
            return candidate

    repo_root = Path(__file__).resolve().parents[3]
    exe = "tomo.exe" if os.name == "nt" else "tomo"
    for profile in ("debug", "release"):
        candidate = repo_root / "target" / profile / exe
        if candidate.is_file():
            return candidate

    which_bin = shutil.which("tomo")
    if which_bin:
        return Path(which_bin)

    raise FileNotFoundError(
        "tomo binary not found in target/debug or target/release; "
        "run `cargo build --locked` from the repository root first"
    )


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _wait_health(base_url: str, proc: subprocess.Popen[bytes], timeout: float = 30.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"tomo exited early with code {proc.returncode}")
        try:
            with urllib.request.urlopen(f"{base_url}/healthz", timeout=1.0) as resp:
                if resp.status == 200:
                    return
        except (urllib.error.URLError, OSError):
            time.sleep(0.1)
    raise TimeoutError(f"Timed out waiting for {base_url}/healthz")


def _get_json(url: str) -> dict:
    with urllib.request.urlopen(url, timeout=10.0) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _extract_first_multipart_part(body: bytes, boundary: str = "tomo-boundary") -> bytes:
    delim = f"--{boundary}".encode("ascii")
    start = body.find(delim)
    assert start != -1, "opening multipart boundary missing"
    after = start + len(delim)
    if body[after : after + 2] == b"\r\n":
        after += 2
    hdr_end = body.find(b"\r\n\r\n", after)
    assert hdr_end != -1, "multipart header terminator missing"
    payload_start = hdr_end + 4
    end_delim = f"\r\n--{boundary}".encode("ascii")
    payload_end = body.find(end_delim, payload_start)
    assert payload_end != -1, "closing multipart boundary missing"
    return body[payload_start:payload_end]


def test_decode_frame_pixels_and_windowing() -> None:
    raw_u16 = struct.pack("<4H", 0, 1024, 1062, 244)
    hu = decode_frame_pixels(
        raw_bytes=raw_u16,
        rows=2,
        columns=2,
        samples_per_pixel=1,
        bits_allocated=16,
        pixel_representation=0,
        rescale_slope=1.0,
        rescale_intercept=-1024.0,
    )
    assert hu.shape == (2, 2)
    np.testing.assert_allclose(hu, np.array([[-1024.0, 0.0], [38.0, -780.0]], dtype=np.float32))

    raw_i16 = struct.pack("<2h", -100, 100)
    signed = decode_frame_pixels(raw_i16, 1, 2, 1, 16, 1)
    np.testing.assert_allclose(signed, np.array([[-100.0, 100.0]], dtype=np.float32))

    raw_u8 = bytes([10, 128, 250, 0])
    u8_arr = decode_frame_pixels(raw_u8, 2, 2, 1, 8, 0)
    assert u8_arr.shape == (2, 2)

    u8_win = window_to_uint8(hu, window_center=-600.0, window_width=1500.0)
    assert u8_win.dtype == np.uint8
    assert u8_win[0, 0] == 55
    assert u8_win[1, 0] > u8_win[1, 1]

    clamp_check = window_to_uint8(
        np.array([[-2000.0, 500.0]], dtype=np.float32),
        window_center=-600.0,
        window_width=1500.0,
    )
    assert clamp_check[0, 0] == 0
    assert clamp_check[0, 1] == 255

    with pytest.raises(ValueError, match="truncated"):
        decode_frame_pixels(b"\x00\x01", 2, 2, 1, 16, 0)
    with pytest.raises(ValueError, match="unsupported"):
        decode_frame_pixels(b"\x00" * 16, 2, 2, 1, 24, 0)


def test_l2_normalize_and_radiomics_embedder() -> None:
    deg = l2_normalize(np.array([np.nan, np.inf, 0.0, 0.0], dtype=np.float32))
    assert deg.shape == (4,)
    assert np.isclose(np.linalg.norm(deg), 1.0)
    assert deg[0] == 1.0

    embedder = RadiomicsEmbedder()
    pixels = np.linspace(-900.0, 200.0, 32 * 32, dtype=np.float32).reshape((32, 32))
    meta = {
        "window_center": -600.0,
        "window_width": 1500.0,
        "slice_thickness": 2.5,
        "pixel_spacing_row_mm": 1.25,
        "pixel_spacing_col_mm": 1.25,
    }
    v1 = embedder.embed_frame(pixels, meta, "CT Chest Pulmonary Nodule")
    v2 = embedder.embed_frame(pixels, meta, "CT Chest Pulmonary Nodule")
    assert v1.shape == (EMBEDDING_DIM,)
    assert v1.dtype == np.float32
    np.testing.assert_array_equal(v1, v2)
    assert np.isclose(np.linalg.norm(v1), 1.0, atol=1e-4)

    q = embedder.embed_text("nodular lung lesion")
    assert q.shape == (EMBEDDING_DIM,)
    assert np.isclose(np.linalg.norm(q), 1.0, atol=1e-4)


def test_openai_compatible_and_biomedclip_guards() -> None:
    captured: dict[str, object] = {}

    class _MockHandler(http.server.BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length).decode("utf-8"))
            captured["auth"] = self.headers.get("Authorization")
            captured["model"] = body.get("model")
            vec = [0.0] * 16
            vec[0] = 3.0
            vec[1] = 4.0
            out = json.dumps({"data": [{"embedding": vec}]}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)

        def log_message(self, format: str, *args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _MockHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        host, port = server.server_address
        client = OpenAICompatibleEmbedder(
            endpoint_url=f"http://{host}:{port}/v1/embeddings",
            api_key="py-secret",
            model="biomed-embed",
        )
        emb = client.embed_text("spiculated nodule")
        assert captured["auth"] == "Bearer py-secret"
        assert captured["model"] == "biomed-embed"
        assert emb.shape == (EMBEDDING_DIM,)
        assert np.isclose(np.linalg.norm(emb), 1.0, atol=1e-4)
        assert np.isclose(emb[0], 0.6, atol=1e-4)
        assert np.isclose(emb[1], 0.8, atol=1e-4)
    finally:
        server.shutdown()
        server.server_close()

    try:
        import open_clip  # noqa: F401
    except ImportError:
        with pytest.raises(ImportError, match="biomedclip"):
            BioMedClipEmbedder()


def test_rust_seed_python_blob_read_embed_write_and_live_reload(tmp_path: Path) -> None:
    bin_path = _find_tomo_binary()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            str(bin_path),
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--data-dir",
            str(tmp_path),
            "--seed-on-start",
        ]
    )
    try:
        _wait_health(base_url, proc)
        stats_before = _get_json(f"{base_url}/api/stats")
        v_series_before = stats_before["series_dataset"]["version"]
        v_frames_before = stats_before["frames_dataset"]["version"]
        assert stats_before["frames_dataset"]["storage_version"] == "2.2"
        assert stats_before["blob_v2_kind_sample"] == "Packed"
        assert stats_before["embedding_provenance"]["active_embedder"] == "local-multimodal-768"
        assert stats_before["embedding_provenance"]["stale_series_count"] == 0
        assert stats_before["embedding_provenance"]["stale_frames_count"] == 0

        # 1. Read Rust-written Lance v2.2 Blob V2 frame directly from Python via pylance
        frames_ds = lance.dataset(tmp_path / "lance" / "dicom_frames.lance")
        slice23_meta = (
            frames_ds.scanner(
                columns=[
                    "rows",
                    "columns",
                    "samples_per_pixel",
                    "bits_allocated",
                    "pixel_representation",
                    "rescale_slope",
                    "rescale_intercept",
                ],
                filter=(
                    f"study_instance_uid = '{CT_STUDY_UID}' "
                    f"AND series_instance_uid = '{CT_SERIES_UID}' "
                    "AND instance_number = 23"
                ),
                with_row_id=True,
            )
            .to_table()
            .to_pylist()
        )
        assert len(slice23_meta) == 1
        meta23 = slice23_meta[0]
        blob = frames_ds.take_blobs("pixel_frame_blob", ids=[int(meta23["_rowid"])])[0]
        assert blob is not None
        with blob as f:
            raw23 = f.read()

        hu23 = decode_frame_pixels(
            raw_bytes=raw23,
            rows=int(meta23["rows"]),
            columns=int(meta23["columns"]),
            samples_per_pixel=int(meta23["samples_per_pixel"]),
            bits_allocated=int(meta23["bits_allocated"]),
            pixel_representation=int(meta23["pixel_representation"]),
            rescale_slope=float(meta23["rescale_slope"]),
            rescale_intercept=float(meta23["rescale_intercept"]),
        )
        assert hu23.shape == (CT_DIM, CT_DIM)
        assert hu23[86, 51] == pytest.approx(38.0)
        assert hu23[96, 64] == pytest.approx(-780.0)

        # 2. Compute & write 768-d embeddings from Python and notify Rust server to reload handles
        report = update_embeddings(
            data_dir=tmp_path,
            embedder=RadiomicsEmbedder(),
            batch_size=32,
            reload_url=base_url,
        )
        assert report.series_updated == 4
        assert report.frames_updated == 128
        assert report.reloaded_stats is not None
        assert report.reloaded_stats["series_dataset"]["version"] > v_series_before
        assert report.reloaded_stats["frames_dataset"]["version"] > v_frames_before
        assert report.reloaded_stats["frames_dataset"]["storage_version"] == "2.2"
        assert report.reloaded_stats["blob_v2_kind_sample"] == "Packed"

        prov = report.reloaded_stats["embedding_provenance"]
        assert prov["series_by_model"] == {"python-radiomics-768": 4}
        assert prov["frames_by_model"] == {"python-radiomics-768": 128}
        assert prov["stale_series_count"] == 4
        assert prov["stale_frames_count"] == 128

        reloaded_frames_ds = lance.dataset(tmp_path / "lance" / "dicom_frames.lance")
        model_sample = (
            reloaded_frames_ds.scanner(columns=["embedding_model"], limit=5)
            .to_table()["embedding_model"]
            .to_pylist()
        )
        assert model_sample == ["python-radiomics-768"] * len(model_sample)

        # 3. Verify live Rust WADO-RS, Cosine KNN Similar Slices, and Vector search use updated data
        nodule_sop = f"{CT_SERIES_UID}.23"
        wado_url = (
            f"{base_url}/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}"
            f"/instances/{nodule_sop}/frames/1"
        )
        with urllib.request.urlopen(wado_url, timeout=10.0) as resp:
            wado_body = resp.read()
        part_bytes = _extract_first_multipart_part(wado_body)
        assert len(part_bytes) == CT_DIM * CT_DIM * 2
        stored_core = int.from_bytes(
            part_bytes[(86 * CT_DIM + 51) * 2 : (86 * CT_DIM + 51) * 2 + 2],
            "little",
        )
        assert stored_core - 1024 == 38

        sim_json = _get_json(
            f"{base_url}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}"
            f"/instances/{nodule_sop}/frames/1/similar?limit=5"
        )
        hits = sim_json["hits"]
        assert len(hits) == 5
        for hit in hits:
            assert hit["series_instance_uid"] == CT_SERIES_UID
            assert hit["sop_instance_uid"] != nodule_sop
            assert hit["similarity"] > 0.85

        vec_json = _get_json(f"{base_url}/api/search?q=nodular&mode=vector")
        assert vec_json["studies"]
        assert vec_json["studies"][0]["patient_name"] == "Rivera^Elena"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def test_time_travel_and_cohort_manifest_interop(tmp_path: Path) -> None:
    # 1. Pure-Python manifest parsing across RFC 4180 multi-line CSV, NDJSON, and JSON
    csv_path = tmp_path / "sample.csv"
    csv_path.write_text(
        'study_instance_uid,series_instance_uid,sr_text\n'
        '"1.2.3","1.2.3.1","Line 1\nLine ""2"", RUL"\n',
        encoding="utf-8",
    )
    csv_rows = load_cohort_manifest(csv_path)
    assert len(csv_rows) == 1
    assert csv_rows[0]["sr_text"] == 'Line 1\nLine "2", RUL'

    ndjson_path = tmp_path / "sample.ndjson"
    ndjson_path.write_text('{"study_instance_uid":"1.2.3","frame_number":1}\n\n', encoding="utf-8")
    assert load_cohort_manifest(ndjson_path) == [{"study_instance_uid": "1.2.3", "frame_number": 1}]

    json_path = tmp_path / "sample.json"
    json_path.write_text('[{"study_instance_uid":"1.2.3","modality":"CT"}]', encoding="utf-8")
    assert load_cohort_manifest(json_path) == [{"study_instance_uid": "1.2.3", "modality": "CT"}]

    with pytest.raises(ValueError, match="Unsupported cohort manifest extension"):
        load_cohort_manifest(tmp_path / "bad.parquet")
    with pytest.raises(ValueError, match=">= 1"):
        open_lance_dataset(tmp_path / "unused", version=0)

    # 2. Live Rust -> Python cohort export + Lance time-travel checkout parity
    bin_path = _find_tomo_binary()
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            str(bin_path),
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--data-dir",
            str(tmp_path),
            "--seed-on-start",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        _wait_health(base_url, proc)
        versions_api = _get_json(f"{base_url}/api/datasets/versions")
        frames_uri = tmp_path / "lance" / "dicom_frames.lance"
        py_versions = list_lance_versions(frames_uri)
        assert [v["version"] for v in py_versions] == [v["version"] for v in versions_api["frames"]]
        pinned_ver = int(versions_api["frames_latest_version"])

        series_csv = tmp_path / "series_export.csv"
        with urllib.request.urlopen(f"{base_url}/api/export/series?format=csv", timeout=10.0) as r:
            series_csv.write_bytes(r.read())
        series_manifest = load_cohort_manifest(series_csv)
        assert len(series_manifest) == 4

        frames_ndjson = tmp_path / f"frames_v{pinned_ver}.ndjson"
        with urllib.request.urlopen(
            f"{base_url}/api/export/frames?format=ndjson&version={pinned_ver}&modality=CT",
            timeout=10.0,
        ) as r:
            assert r.headers.get("X-Lance-Dataset-Version") == str(pinned_ver)
            frames_ndjson.write_bytes(r.read())

        exported_frames = load_cohort_manifest(frames_ndjson)
        assert len(exported_frames) == 64

        ds_pinned = open_lance_dataset(frames_uri, version=pinned_ver)
        assert ds_pinned.version == pinned_ver
        assert ds_pinned.count_rows(filter=f"series_instance_uid = '{CT_SERIES_UID}'") == len(
            exported_frames
        )
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def test_onnx_export_cli_parser_and_optional_dep_guard(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    import builtins

    from tomo_embed.onnx_export import (
        DEFAULT_BIOMEDCLIP_MODEL,
        build_export_parser,
        export_biomedclip_to_onnx,
    )

    parser = build_export_parser()
    args = parser.parse_args([])
    assert args.model == DEFAULT_BIOMEDCLIP_MODEL
    assert args.image_size == 224
    assert args.opset == 17
    assert args.quantize_int8 is False

    custom = parser.parse_args(
        ["--output-dir", str(tmp_path), "--image-size", "256", "--opset", "18", "--quantize-int8"]
    )
    assert custom.image_size == 256
    assert custom.opset == 18
    assert custom.quantize_int8 is True

    with pytest.raises(ValueError, match="image_size"):
        export_biomedclip_to_onnx(DEFAULT_BIOMEDCLIP_MODEL, tmp_path, image_size=4)
    with pytest.raises(ValueError, match="opset"):
        export_biomedclip_to_onnx(DEFAULT_BIOMEDCLIP_MODEL, tmp_path, opset=12)

    orig_import = builtins.__import__

    def _missing_torch(name: str, *a: object, **kw: object) -> object:
        if name in ("torch", "open_clip"):
            raise ImportError(f"simulated missing {name}")
        return orig_import(name, *a, **kw)  # type: ignore[arg-type]

    monkeypatch.setattr(builtins, "__import__", _missing_torch)
    with pytest.raises(ImportError, match="uv sync --extra biomedclip"):
        export_biomedclip_to_onnx(DEFAULT_BIOMEDCLIP_MODEL, tmp_path)
