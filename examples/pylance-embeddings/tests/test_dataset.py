"""Unit and live Rust <-> Python patient-stratified LanceCohortDataset tests."""

from __future__ import annotations

import json
import struct
import subprocess
import urllib.request
from pathlib import Path

import lance
import numpy as np
import pyarrow as pa
import pytest
from test_interop import _find_tomo_binary, _free_port, _get_json, _wait_health

from tomo_embed import (
    LanceCohortDataset,
    assign_patient_split,
    assign_patient_splits,
    decode_cohort_tags,
)


def _post_json(url: str, payload: dict[str, object]) -> dict[str, object]:
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=15.0) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _write_synthetic_cohort(
    root: Path,
    *,
    num_patients: int = 12,
    frames_per_series: int = 3,
    include_cohort_tags: bool = True,
) -> None:
    lance_dir = root / "lance"
    lance_dir.mkdir(parents=True, exist_ok=True)

    series_rows: list[dict[str, object]] = []
    frame_studies: list[str] = []
    frame_series: list[str] = []
    frame_sops: list[str] = []
    frame_insts: list[int] = []
    frame_nums: list[int] = []
    frame_sorts: list[int] = []
    frame_rows: list[int] = []
    frame_cols: list[int] = []
    frame_spp: list[int] = []
    frame_bits: list[int] = []
    frame_rep: list[int] = []
    frame_slope: list[float] = []
    frame_intercept: list[float] = []
    frame_wc: list[float] = []
    frame_ww: list[float] = []
    frame_blobs: list[bytes] = []

    for p_idx in range(num_patients):
        pid = f"PAT-{p_idx:03d}"
        study_uid = f"1.2.826.0.1.9000.{p_idx}"

        # Series 1: CT imaging series (even patients get validated+lung, odd get lung only)
        ct_series_uid = f"{study_uid}.1"
        tags_str = "|lung|validated|" if p_idx % 2 == 0 else "|lung|"
        ct_row: dict[str, object] = {
            "study_instance_uid": study_uid,
            "series_instance_uid": ct_series_uid,
            "patient_id": pid,
            "modality": "CT",
            "body_part_examined": "CHEST",
            "series_description": f"Thorax CT {pid}",
        }
        if include_cohort_tags:
            ct_row["cohort_tags"] = tags_str
        series_rows.append(ct_row)

        for f_idx in range(frames_per_series):
            val = 1024 + p_idx * 10 + f_idx
            raw = struct.pack("<16H", *([val] * 16))
            frame_studies.append(study_uid)
            frame_series.append(ct_series_uid)
            frame_sops.append(f"{ct_series_uid}.{f_idx + 1}")
            frame_insts.append(f_idx + 1)
            frame_nums.append(1)
            frame_sorts.append(f_idx)
            frame_rows.append(4)
            frame_cols.append(4)
            frame_spp.append(1)
            frame_bits.append(16)
            frame_rep.append(0)
            frame_slope.append(1.0)
            frame_intercept.append(-1024.0)
            frame_wc.append(-600.0)
            frame_ww.append(1500.0)
            frame_blobs.append(raw)

        # Series 2: SR non-imaging report sharing same patient_id + lung|validated tags
        sr_series_uid = f"{study_uid}.2"
        sr_row: dict[str, object] = {
            "study_instance_uid": study_uid,
            "series_instance_uid": sr_series_uid,
            "patient_id": pid,
            "modality": "SR",
            "body_part_examined": "CHEST",
            "series_description": f"Thorax Report {pid}",
        }
        if include_cohort_tags:
            sr_row["cohort_tags"] = "|lung|validated|"
        series_rows.append(sr_row)

    series_fields = [
        pa.field("study_instance_uid", pa.string(), nullable=False),
        pa.field("series_instance_uid", pa.string(), nullable=False),
        pa.field("patient_id", pa.string(), nullable=False),
        pa.field("modality", pa.string(), nullable=False),
        pa.field("body_part_examined", pa.string(), nullable=False),
        pa.field("series_description", pa.string(), nullable=False),
    ]
    if include_cohort_tags:
        series_fields.append(pa.field("cohort_tags", pa.string(), nullable=True))

    series_table = pa.Table.from_pylist(series_rows, schema=pa.schema(series_fields))
    lance.write_dataset(series_table, lance_dir / "dicom_series.lance", mode="overwrite")

    frames_schema = pa.schema(
        [
            pa.field("study_instance_uid", pa.string(), nullable=False),
            pa.field("series_instance_uid", pa.string(), nullable=False),
            pa.field("sop_instance_uid", pa.string(), nullable=False),
            pa.field("instance_number", pa.int32(), nullable=False),
            pa.field("frame_number", pa.int32(), nullable=False),
            pa.field("slice_sort_index", pa.int32(), nullable=False),
            pa.field("rows", pa.int32(), nullable=False),
            pa.field("columns", pa.int32(), nullable=False),
            pa.field("samples_per_pixel", pa.int32(), nullable=False),
            pa.field("bits_allocated", pa.int32(), nullable=False),
            pa.field("pixel_representation", pa.int32(), nullable=False),
            pa.field("rescale_slope", pa.float64(), nullable=False),
            pa.field("rescale_intercept", pa.float64(), nullable=False),
            pa.field("window_center", pa.float64(), nullable=False),
            pa.field("window_width", pa.float64(), nullable=False),
            lance.blob_field("pixel_frame_blob", nullable=True, inline_size_threshold=0),
        ]
    )
    frames_batch = pa.RecordBatch.from_arrays(
        [
            pa.array(frame_studies, type=pa.string()),
            pa.array(frame_series, type=pa.string()),
            pa.array(frame_sops, type=pa.string()),
            pa.array(frame_insts, type=pa.int32()),
            pa.array(frame_nums, type=pa.int32()),
            pa.array(frame_sorts, type=pa.int32()),
            pa.array(frame_rows, type=pa.int32()),
            pa.array(frame_cols, type=pa.int32()),
            pa.array(frame_spp, type=pa.int32()),
            pa.array(frame_bits, type=pa.int32()),
            pa.array(frame_rep, type=pa.int32()),
            pa.array(frame_slope, type=pa.float64()),
            pa.array(frame_intercept, type=pa.float64()),
            pa.array(frame_wc, type=pa.float64()),
            pa.array(frame_ww, type=pa.float64()),
            lance.blob_array(frame_blobs),
        ],
        schema=frames_schema,
    )
    lance.write_dataset(
        frames_batch,
        lance_dir / "dicom_frames.lance",
        schema=frames_schema,
        mode="overwrite",
        data_storage_version="2.2",
    )


def test_decode_cohort_tags_and_patient_splits() -> None:
    assert decode_cohort_tags(None) == []
    assert decode_cohort_tags("  ") == []
    assert decode_cohort_tags("|Lung-RADS, baseline|LUNG-rads|") == ["baseline", "lung-rads"]

    pids = [f"PAT-{i:04d}" for i in range(250)]
    s1 = assign_patient_splits(pids, ratios=(0.7, 0.15, 0.15), seed=42)
    s2 = assign_patient_splits(reversed(pids), ratios=(0.7, 0.15, 0.15), seed=42)
    assert s1 == s2

    counts = {k: sum(1 for v in s1.values() if v == k) for k in ("train", "val", "test")}
    assert sum(counts.values()) == len(pids)
    assert 150 <= counts["train"] <= 195
    assert 20 <= counts["val"] <= 60
    assert 20 <= counts["test"] <= 60

    assert assign_patient_split("P-1", ratios=(1.0, 0.0, 0.0)) == "train"
    for i in range(40):
        assert assign_patient_split(f"P-{i}", ratios=(0.8, 0.2, 0.0)) in ("train", "val")

    with pytest.raises(ValueError, match="sum to 1.0"):
        assign_patient_split("P-1", ratios=(0.5, 0.2, 0.1))
    with pytest.raises(ValueError, match=">= 0"):
        assign_patient_split("P-1", ratios=(-0.1, 0.6, 0.5))


def test_lance_cohort_dataset_patient_stratified_zero_leakage(tmp_path: Path) -> None:
    _write_synthetic_cohort(tmp_path, num_patients=15, frames_per_series=3)

    full_ds = LanceCohortDataset(tmp_path, tags=["lung"], modalities=["CT"])
    assert len(full_ds) == 45
    assert len(full_ds.patient_ids()) == 15

    # Patient-stratified train / val / test splits have strictly disjoint patient_ids
    splits = {
        name: LanceCohortDataset(
            tmp_path,
            tags=["lung"],
            split=name,  # type: ignore[arg-type]
            split_ratios=(0.6, 0.2, 0.2),
            split_seed=7,
        )
        for name in ("train", "val", "test")
    }
    p_train = splits["train"].patient_ids()
    p_val = splits["val"].patient_ids()
    p_test = splits["test"].patient_ids()
    assert p_train.isdisjoint(p_val)
    assert p_train.isdisjoint(p_test)
    assert p_val.isdisjoint(p_test)
    assert len(p_train) + len(p_val) + len(p_test) == 15
    assert sum(len(ds) for ds in splits.values()) == len(full_ds)

    # AND vs ANY tag matching
    all_match = LanceCohortDataset(tmp_path, tags=["lung", "validated"], match_all_tags=True)
    any_match = LanceCohortDataset(tmp_path, tags=["lung", "validated"], match_all_tags=False)
    assert len(all_match) == 24  # 8 even patients * 3 CT frames
    assert len(any_match) == 45  # all 15 CT series match "lung"

    # __getitem__ vs iter_batches parity, negative indexing, and window/transform support
    sample_zero = full_ds[0]
    sample_last = full_ds[-1]
    assert sample_zero["pixels"].shape == (4, 4)
    assert sample_zero["pixels"].dtype == np.float32
    assert float(sample_zero["pixels"][0, 0]) == pytest.approx(0.0)
    assert float(sample_last["pixels"][0, 0]) == pytest.approx(14 * 10 + 2)

    batched_items = [item for batch in full_ds.iter_batches(batch_size=10) for item in batch]
    assert len(batched_items) == len(full_ds)
    np.testing.assert_allclose(batched_items[0]["pixels"], sample_zero["pixels"])
    np.testing.assert_allclose(batched_items[-1]["pixels"], sample_last["pixels"])

    win_ds = LanceCohortDataset(
        tmp_path,
        tags=["lung"],
        window=True,
        transform=lambda arr, meta: (arr, meta["patient_id"]),
    )
    arr_u8, pid_tag = win_ds[0]["pixels"]
    assert arr_u8.dtype == np.uint8
    assert pid_tag == win_ds[0]["patient_id"]


def test_lance_cohort_dataset_legacy_without_cohort_tags_column(tmp_path: Path) -> None:
    _write_synthetic_cohort(tmp_path, num_patients=4, frames_per_series=2, include_cohort_tags=False)
    legacy_all = LanceCohortDataset(tmp_path)
    assert len(legacy_all) == 8
    legacy_tagged = LanceCohortDataset(tmp_path, tags=["missing"])
    assert len(legacy_tagged) == 0


def test_live_rust_bulk_tags_and_time_travel_ml_dataset(tmp_path: Path) -> None:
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
        stats_before = _get_json(f"{base_url}/api/stats")
        pre_tag_series_version = int(stats_before["series_dataset"]["version"])
        search_json = _get_json(f"{base_url}/api/search")
        targets = [
            {
                "study_instance_uid": series["study_instance_uid"],
                "series_instance_uid": series["series_instance_uid"],
            }
            for study in search_json["studies"]
            for series in study["series"]
        ]
        report = _post_json(
            f"{base_url}/api/tags/bulk",
            {"series": targets, "add_tags": ["ml-cohort-v1", "pneumo"]},
        )
        assert report["series_matched"] == len(targets)
        assert report["series_updated"] == len(targets)
        tagged_series_version = int(report["series_version"])

        # Historical version prior to bulk tag has 0 matching series
        historical_ds = LanceCohortDataset(
            tmp_path,
            tags=["ml-cohort-v1"],
            series_version=pre_tag_series_version,
        )
        assert len(historical_ds) == 0

        # Pinned post-bulk-tag version loads all imaging CT/MR/SEG frames (excluding SR)
        latest_imaging = LanceCohortDataset(
            tmp_path,
            tags=["ml-cohort-v1", "pneumo"],
            modalities=["CT", "MR"],
            series_version=tagged_series_version,
        )
        assert len(latest_imaging) == 112  # 64 CT + 48 MR frames from phantoms
        sample = latest_imaging[0]
        assert sample["pixels"].ndim == 2
        assert sample["cohort_tags"] == ["ml-cohort-v1", "pneumo"]
        assert sample["series_version"] == tagged_series_version

        train_ds = LanceCohortDataset(
            tmp_path,
            tags=["ml-cohort-v1"],
            modalities=["CT", "MR"],
            split="train",
            split_ratios=(0.5, 0.5, 0.0),
            split_seed=12,
        )
        val_ds = LanceCohortDataset(
            tmp_path,
            tags=["ml-cohort-v1"],
            modalities=["CT", "MR"],
            split="val",
            split_ratios=(0.5, 0.5, 0.0),
            split_seed=12,
        )
        assert train_ds.patient_ids().isdisjoint(val_ds.patient_ids())
        assert len(train_ds) + len(val_ds) == len(latest_imaging)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
