"""End-to-end zero-pylance DuckDB Lance SQL interop tests against a seeded Tomo store."""

from __future__ import annotations

import importlib.util
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import duckdb
import pytest

from tomo_lakehouse_sql import (
    cohort_summary,
    connect_tomo,
    export_cohort_parquet,
    inspect_dicom_json_headers,
    search_fts,
    search_similar_frames,
    search_similar_series,
    series_geometry_qc,
)

REPO_ROOT = Path(__file__).resolve().parents[3]


def _resolve_tomo_binary() -> Path:
    env_bin = os.environ.get("TOMO_BIN")
    if env_bin:
        candidate = Path(env_bin)
        if candidate.is_file():
            return candidate
        raise FileNotFoundError(f"TOMO_BIN points to missing file: {candidate}")

    for name in ("tomo", "tomo"):
        for profile in ("debug", "release"):
            candidate = REPO_ROOT / "target" / profile / name
            if candidate.is_file():
                return candidate
    raise FileNotFoundError(
        "No compiled Tomo binary found under target/{debug,release}/{tomo,tomo}. "
        "Run `cargo build --locked` at the repository root first."
    )


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


@pytest.fixture(scope="session")
def seeded_lance_dir() -> Path:
    binary = _resolve_tomo_binary()
    data_dir = Path(tempfile.mkdtemp(prefix="tomo-lakehouse-sql-"))
    port = _free_port()
    proc = subprocess.Popen(
        [
            str(binary),
            "--port",
            str(port),
            "--data-dir",
            str(data_dir),
            "--seed-on-start",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        health_url = f"http://127.0.0.1:{port}/healthz"
        deadline = time.monotonic() + 45.0
        ready = False
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                _, err = proc.communicate(timeout=5)
                raise RuntimeError(f"Tomo server exited early ({proc.returncode}): {err}")
            try:
                with urllib.request.urlopen(health_url, timeout=1.0) as resp:
                    if resp.status == 200:
                        ready = True
                        break
            except (OSError, urllib.error.URLError):
                time.sleep(0.2)
        if not ready:
            raise TimeoutError(f"Timed out waiting for {health_url}")
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)

    try:
        lance_dir = data_dir / "lance"
        assert (lance_dir / "dicom_series.lance").exists()
        assert (lance_dir / "dicom_frames.lance").exists()
        yield lance_dir
    finally:
        shutil.rmtree(data_dir, ignore_errors=True)


def test_attach_discovers_both_tables_without_pylance(seeded_lance_dir: Path) -> None:
    assert importlib.util.find_spec("lance") is None
    assert "lance" not in sys.modules

    con = connect_tomo(seeded_lance_dir)
    try:
        tables = {row[2]: row[3] for row in con.execute("SHOW ALL TABLES").fetchall()}
        assert "dicom_series" in tables
        assert "dicom_frames" in tables
        assert "cohort_tags" in tables["dicom_series"]
        assert "pixel_frame_blob" in tables["dicom_frames"]
    finally:
        con.close()


def test_cohort_summary_and_zero_blob_join(seeded_lance_dir: Path) -> None:
    con = connect_tomo(seeded_lance_dir)
    try:
        summary = cohort_summary(con)
        by_modality = {row["modality"]: row["total_frames"] for row in summary}
        assert by_modality == {"CT": 64, "MR": 48, "SEG": 16, "SR": 0}

        qc_rows = series_geometry_qc(con)
        assert len(qc_rows) == 3
        assert sum(int(row["frames"]) for row in qc_rows) == 128

        by_qc_mod = {row["modality"]: row for row in qc_rows}
        assert by_qc_mod["CT"]["z_min_mm"] == pytest.approx(-80.0)
        assert by_qc_mod["CT"]["z_max_mm"] == pytest.approx(77.5)
        assert by_qc_mod["MR"]["z_min_mm"] == pytest.approx(-72.0)
        assert by_qc_mod["MR"]["z_max_mm"] == pytest.approx(69.0)
        assert by_qc_mod["SEG"]["z_min_mm"] == pytest.approx(-37.5)
        assert by_qc_mod["SEG"]["z_max_mm"] == pytest.approx(-12.5)
    finally:
        con.close()


def test_dicom_json_header_sql_extraction(seeded_lance_dir: Path) -> None:
    con = connect_tomo(seeded_lance_dir)
    try:
        rows = inspect_dicom_json_headers(con, limit=12)
        assert len(rows) == 12
        for row in rows:
            assert row["sop_instance_uid"]
            assert row["modality"] in {"CT", "MR", "SEG"}
            assert row["transfer_syntax_uid"] == "1.2.840.10008.1.2.1"
    finally:
        con.close()


def test_lance_fts_and_vector_search(seeded_lance_dir: Path) -> None:
    con = connect_tomo(seeded_lance_dir)
    try:
        fts_hits = search_fts(con, seeded_lance_dir, "spiculated nodule", k=5)
        assert len(fts_hits) >= 1
        assert fts_hits[0]["patient_name"] == "Rivera^Elena"
        assert float(fts_hits[0]["_score"]) > 0.0

        series_hits = search_similar_series(con, seeded_lance_dir, seed_modality="CT", k=4)
        assert len(series_hits) == 4
        assert series_hits[0]["modality"] == "CT"
        assert float(series_hits[0]["_distance"]) == pytest.approx(0.0, abs=1e-5)

        sop_row = con.execute(
            """
            SELECT f.sop_instance_uid
            FROM tomo.main.dicom_frames f
            JOIN tomo.main.dicom_series s
              USING (study_instance_uid, series_instance_uid)
            WHERE s.modality = 'CT' AND f.instance_number = 23
            LIMIT 1
            """
        ).fetchone()
        assert sop_row is not None
        frame_hits = search_similar_frames(con, seeded_lance_dir, sop_row[0], k=5)
        assert len(frame_hits) == 5
        assert frame_hits[0]["sop_instance_uid"] == sop_row[0]
        assert float(frame_hits[0]["_distance"]) == pytest.approx(0.0, abs=1e-5)
    finally:
        con.close()


def test_export_cohort_parquet(seeded_lance_dir: Path, tmp_path: Path) -> None:
    con = connect_tomo(seeded_lance_dir)
    parquet_path = tmp_path / "cohort_series.parquet"
    try:
        export_cohort_parquet(con, parquet_path)
    finally:
        con.close()

    assert parquet_path.is_file()
    verify_con = duckdb.connect()
    try:
        rows = verify_con.execute(
            "SELECT modality, frame_count, indexed_frames FROM read_parquet(?) ORDER BY modality",
            [str(parquet_path)],
        ).fetchall()
        assert rows == [("CT", 64, 64), ("MR", 48, 48), ("SEG", 16, 16), ("SR", 0, 0)]
    finally:
        verify_con.close()


def test_s3_minio_duckdb_lakehouse_interop(tmp_path: Path) -> None:
    s3_uri = os.environ.get("TOMO_S3_LANCE_URI", "").strip()
    if not s3_uri:
        pytest.skip("TOMO_S3_LANCE_URI not set")

    assert importlib.util.find_spec("lance") is None
    assert "lance" not in sys.modules

    con = connect_tomo(s3_uri)
    try:
        summary = cohort_summary(con)
        by_modality = {row["modality"]: row["total_frames"] for row in summary}
        assert by_modality == {"CT": 64, "MR": 48, "SEG": 16, "SR": 0}

        qc_rows = series_geometry_qc(con)
        assert len(qc_rows) == 3
        assert sum(int(row["frames"]) for row in qc_rows) == 128

        headers = inspect_dicom_json_headers(con, limit=8)
        assert len(headers) == 8
        assert all(row["transfer_syntax_uid"] == "1.2.840.10008.1.2.1" for row in headers)

        fts_hits = search_fts(con, s3_uri, "spiculated nodule", k=5)
        assert len(fts_hits) >= 1
        assert fts_hits[0]["patient_name"] == "Rivera^Elena"

        series_hits = search_similar_series(con, s3_uri, seed_modality="CT", k=4)
        assert len(series_hits) == 4
        assert series_hits[0]["modality"] == "CT"

        parquet_path = tmp_path / "s3_cohort.parquet"
        export_cohort_parquet(con, parquet_path)
    finally:
        con.close()

    verify_con = duckdb.connect()
    try:
        rows = verify_con.execute(
            "SELECT modality, frame_count, indexed_frames FROM read_parquet(?) ORDER BY modality",
            [str(parquet_path)],
        ).fetchall()
        assert rows == [("CT", 64, 64), ("MR", 48, 48), ("SEG", 16, 16), ("SR", 0, 0)]
    finally:
        verify_con.close()
