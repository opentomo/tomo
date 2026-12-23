"""Patient-stratified, version-pinned ML cohort Dataset over Lance v2.2 Blob V2."""

from __future__ import annotations

import hashlib
import math
from collections.abc import Callable, Iterable, Iterator, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Literal

import numpy as np

from tomo_embed.loader import (
    FRAME_METADATA_COLUMNS,
    decode_frame_pixels,
    open_lance_dataset,
    window_to_uint8,
)

SplitName = Literal["train", "val", "test"]
NON_IMAGING_MODALITIES: frozenset[str] = frozenset({"SR", "SEG"})


def decode_cohort_tags(raw: str | None) -> list[str]:
    """Decode pipe- or comma-delimited persisted cohort_tags into sorted unique tokens."""
    if raw is None:
        return []
    tokens: set[str] = set()
    for chunk in str(raw).replace(",", "|").split("|"):
        cleaned = chunk.strip().lower()
        if cleaned:
            tokens.add(cleaned)
    return sorted(tokens)


def _validate_split_ratios(ratios: tuple[float, float, float]) -> tuple[float, float, float]:
    if len(ratios) != 3:
        raise ValueError(f"split_ratios must have 3 elements (train, val, test), got {len(ratios)}")
    train_r, val_r, test_r = (float(ratios[0]), float(ratios[1]), float(ratios[2]))
    for name, val in (("train", train_r), ("val", val_r), ("test", test_r)):
        if not math.isfinite(val) or val < 0.0:
            raise ValueError(f"split ratio '{name}' must be finite and >= 0, got {val}")
    total = train_r + val_r + test_r
    if abs(total - 1.0) > 1e-6:
        raise ValueError(f"split_ratios must sum to 1.0, got {total:.6f}")
    return (train_r, val_r, test_r)


def assign_patient_split(
    patient_id: str,
    ratios: tuple[float, float, float] = (0.8, 0.1, 0.1),
    seed: int = 42,
) -> SplitName:
    """Deterministically assign a patient_id to train, val, or test using SHA-256 hashing."""
    train_r, val_r, test_r = _validate_split_ratios(ratios)
    digest = hashlib.sha256(f"{seed}:{patient_id}".encode()).digest()[:8]
    u = int.from_bytes(digest, "big") / float(1 << 64)

    if train_r > 0.0 and u < train_r:
        return "train"
    if val_r > 0.0 and u < train_r + val_r:
        return "val"
    if test_r > 0.0:
        return "test"
    return "val" if val_r > 0.0 else "train"


def assign_patient_splits(
    patient_ids: Iterable[str],
    ratios: tuple[float, float, float] = (0.8, 0.1, 0.1),
    seed: int = 42,
) -> dict[str, SplitName]:
    """Map each unique patient_id deterministically to its train/val/test split."""
    _validate_split_ratios(ratios)
    return {pid: assign_patient_split(pid, ratios=ratios, seed=seed) for pid in set(patient_ids)}


@dataclass(frozen=True, slots=True)
class _SeriesInfo:
    study_instance_uid: str
    series_instance_uid: str
    patient_id: str
    modality: str
    body_part_examined: str
    series_description: str
    cohort_tags: tuple[str, ...]
    split: SplitName


@dataclass(frozen=True, slots=True)
class _FrameIndexEntry:
    rowid: int
    series: _SeriesInfo
    sop_instance_uid: str
    instance_number: int
    frame_number: int
    slice_sort_index: int
    rows: int
    columns: int
    samples_per_pixel: int
    bits_allocated: int
    pixel_representation: int
    rescale_slope: float
    rescale_intercept: float
    window_center: float
    window_width: float


class LanceCohortDataset:
    """Zero-copy, patient-stratified ML Dataset over tomo Lance v2.2 tables.

    Compatible both standalone (indexing & batched `take_blobs` streaming) and with
    `torch.utils.data.DataLoader(dataset, ...)` when PyTorch is installed.
    """

    def __init__(
        self,
        data_dir: str | Path | None = None,
        *,
        series_uri: str | Path | None = None,
        frames_uri: str | Path | None = None,
        tags: Sequence[str] | None = None,
        match_all_tags: bool = True,
        modalities: Sequence[str] | None = None,
        exclude_non_imaging: bool = True,
        split: SplitName | None = None,
        split_ratios: tuple[float, float, float] = (0.8, 0.1, 0.1),
        split_seed: int = 42,
        series_version: int | None = None,
        frames_version: int | None = None,
        window: bool = False,
        transform: Callable[[np.ndarray, dict[str, Any]], Any] | None = None,
    ) -> None:
        if split is not None and split not in ("train", "val", "test"):
            raise ValueError(f"split must be 'train', 'val', 'test', or None; got {split!r}")
        validated_ratios = _validate_split_ratios(split_ratios)

        if series_uri is None or frames_uri is None:
            if data_dir is None:
                raise ValueError("Provide data_dir or both series_uri and frames_uri")
            base = Path(data_dir)
            resolved_series_uri: str | Path = series_uri or (base / "lance" / "dicom_series.lance")
            resolved_frames_uri: str | Path = frames_uri or (base / "lance" / "dicom_frames.lance")
        else:
            resolved_series_uri = series_uri
            resolved_frames_uri = frames_uri

        self._series_ds = open_lance_dataset(resolved_series_uri, version=series_version)
        self._frames_ds = open_lance_dataset(resolved_frames_uri, version=frames_version)
        self._series_version = int(self._series_ds.version)
        self._frames_version = int(self._frames_ds.version)
        self.split = split
        self.window = bool(window)
        self.transform = transform

        req_tags = tuple(dict.fromkeys(t.strip().lower() for t in (tags or ()) if t.strip()))
        req_tag_set = set(req_tags)
        allowed_modalities = (
            {m.strip().upper() for m in modalities if m.strip()}
            if modalities is not None
            else None
        )

        series_cols = [
            "study_instance_uid",
            "series_instance_uid",
            "patient_id",
            "modality",
            "body_part_examined",
            "series_description",
        ]
        schema_names = set(self._series_ds.schema.names)
        has_cohort_tags = "cohort_tags" in schema_names
        if has_cohort_tags:
            series_cols.append("cohort_tags")

        series_table = self._series_ds.scanner(columns=series_cols).to_table()
        matched_series: dict[tuple[str, str], _SeriesInfo] = {}
        all_split_series: dict[tuple[str, str], _SeriesInfo] = {}

        for row in series_table.to_pylist():
            study_uid = str(row["study_instance_uid"])
            series_uid = str(row["series_instance_uid"])
            modality = str(row.get("modality") or "").strip().upper()
            if allowed_modalities is not None:
                if modality not in allowed_modalities:
                    continue
            elif exclude_non_imaging and modality in NON_IMAGING_MODALITIES:
                continue

            row_tags = tuple(decode_cohort_tags(row.get("cohort_tags") if has_cohort_tags else None))
            if req_tag_set:
                row_tag_set = set(row_tags)
                if match_all_tags and not req_tag_set.issubset(row_tag_set):
                    continue
                if not match_all_tags and not any(t in row_tag_set for t in req_tag_set):
                    continue

            patient_id = str(row.get("patient_id") or "").strip() or study_uid
            row_split = assign_patient_split(patient_id, ratios=validated_ratios, seed=split_seed)
            info = _SeriesInfo(
                study_instance_uid=study_uid,
                series_instance_uid=series_uid,
                patient_id=patient_id,
                modality=modality,
                body_part_examined=str(row.get("body_part_examined") or ""),
                series_description=str(row.get("series_description") or ""),
                cohort_tags=row_tags,
                split=row_split,
            )
            key = (study_uid, series_uid)
            all_split_series[key] = info
            if split is None or row_split == split:
                matched_series[key] = info

        self._all_matched_series = all_split_series
        self._matched_series = matched_series
        entries: list[_FrameIndexEntry] = []

        if matched_series:
            scanner = self._frames_ds.scanner(
                columns=list(FRAME_METADATA_COLUMNS),
                with_row_id=True,
                batch_size=256,
            )
            for batch in scanner.to_batches():
                for row in batch.to_pylist():
                    key = (str(row["study_instance_uid"]), str(row["series_instance_uid"]))
                    info = matched_series.get(key)
                    if info is None:
                        continue
                    entries.append(
                        _FrameIndexEntry(
                            rowid=int(row["_rowid"]),
                            series=info,
                            sop_instance_uid=str(row["sop_instance_uid"]),
                            instance_number=int(row["instance_number"]),
                            frame_number=int(row["frame_number"]),
                            slice_sort_index=int(row["slice_sort_index"]),
                            rows=int(row["rows"]),
                            columns=int(row["columns"]),
                            samples_per_pixel=int(row["samples_per_pixel"]),
                            bits_allocated=int(row["bits_allocated"]),
                            pixel_representation=int(row["pixel_representation"]),
                            rescale_slope=float(row["rescale_slope"]),
                            rescale_intercept=float(row["rescale_intercept"]),
                            window_center=float(row["window_center"]),
                            window_width=float(row["window_width"]),
                        )
                    )

        entries.sort(
            key=lambda e: (
                e.series.patient_id,
                e.series.study_instance_uid,
                e.series.series_instance_uid,
                e.slice_sort_index,
                e.frame_number,
                e.sop_instance_uid,
            )
        )
        self._entries = entries

    @property
    def series_version(self) -> int:
        return self._series_version

    @property
    def frames_version(self) -> int:
        return self._frames_version

    def patient_ids(self) -> set[str]:
        """Return unique patient_id values represented in this filtered dataset view."""
        return {entry.series.patient_id for entry in self._entries}

    def split_summary(self) -> dict[str, dict[str, int]]:
        """Summarize patient and series counts across splits for the tag/modality filter."""
        patients_by_split: dict[str, set[str]] = {"train": set(), "val": set(), "test": set()}
        series_by_split: dict[str, int] = {"train": 0, "val": 0, "test": 0}
        frames_by_split: dict[str, int] = {"train": 0, "val": 0, "test": 0}
        for info in self._all_matched_series.values():
            patients_by_split[info.split].add(info.patient_id)
            series_by_split[info.split] += 1
        for entry in self._entries:
            frames_by_split[entry.series.split] += 1
        return {
            name: {
                "patients": len(patients_by_split[name]),
                "series": series_by_split[name],
                "frames": frames_by_split[name],
            }
            for name in ("train", "val", "test")
        }

    def __len__(self) -> int:
        return len(self._entries)

    def _decode_sample(self, entry: _FrameIndexEntry, blob: Any) -> dict[str, Any]:
        if blob is None:
            raise ValueError(
                f"null pixel_frame_blob for SOP {entry.sop_instance_uid} "
                f"frame {entry.frame_number} (rowid={entry.rowid})"
            )
        with blob as handle:
            raw_bytes = handle.read()

        pixels: Any = decode_frame_pixels(
            raw_bytes=raw_bytes,
            rows=entry.rows,
            columns=entry.columns,
            samples_per_pixel=entry.samples_per_pixel,
            bits_allocated=entry.bits_allocated,
            pixel_representation=entry.pixel_representation,
            rescale_slope=entry.rescale_slope,
            rescale_intercept=entry.rescale_intercept,
        )
        if self.window:
            pixels = window_to_uint8(
                pixels,
                window_center=entry.window_center,
                window_width=entry.window_width,
            )

        sample: dict[str, Any] = {
            "pixels": pixels,
            "patient_id": entry.series.patient_id,
            "study_instance_uid": entry.series.study_instance_uid,
            "series_instance_uid": entry.series.series_instance_uid,
            "sop_instance_uid": entry.sop_instance_uid,
            "frame_number": entry.frame_number,
            "slice_sort_index": entry.slice_sort_index,
            "modality": entry.series.modality,
            "body_part_examined": entry.series.body_part_examined,
            "series_description": entry.series.series_description,
            "cohort_tags": list(entry.series.cohort_tags),
            "split": entry.series.split,
            "rows": entry.rows,
            "columns": entry.columns,
            "window_center": entry.window_center,
            "window_width": entry.window_width,
            "series_version": self._series_version,
            "frames_version": self._frames_version,
        }
        if self.transform is not None:
            sample["pixels"] = self.transform(pixels, sample)
        return sample

    def __getitem__(self, index: int) -> dict[str, Any]:
        n = len(self._entries)
        if index < 0:
            index += n
        if index < 0 or index >= n:
            raise IndexError(f"index {index} out of range for dataset of length {n}")
        entry = self._entries[index]
        blobs = self._frames_ds.take_blobs("pixel_frame_blob", ids=[entry.rowid])
        return self._decode_sample(entry, blobs[0])

    def __iter__(self) -> Iterator[dict[str, Any]]:
        for batch in self.iter_batches(batch_size=32):
            yield from batch

    def iter_batches(
        self,
        batch_size: int = 32,
        *,
        shuffle: bool = False,
        seed: int = 0,
    ) -> Iterator[list[dict[str, Any]]]:
        """Yield decoded batches using grouped Lance take_blobs(ids=...) reads."""
        if batch_size < 1:
            raise ValueError(f"batch_size must be >= 1, got {batch_size}")
        indices = np.arange(len(self._entries), dtype=np.int64)
        if shuffle:
            rng = np.random.default_rng(seed)
            rng.shuffle(indices)

        for start in range(0, len(indices), batch_size):
            batch_entries = [self._entries[int(i)] for i in indices[start : start + batch_size]]
            row_ids = [entry.rowid for entry in batch_entries]
            blobs = self._frames_ds.take_blobs("pixel_frame_blob", ids=row_ids)
            yield [
                self._decode_sample(entry, blob)
                for entry, blob in zip(batch_entries, blobs, strict=True)
            ]
