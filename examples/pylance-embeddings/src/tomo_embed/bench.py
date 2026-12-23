"""Head-to-head Python ML DataLoader benchmark: Lance v2.2 Blob V2 vs SQLite + flat files."""

from __future__ import annotations

import argparse
import json
import random
import sqlite3
import statistics
import tempfile
import time
from pathlib import Path
from typing import Any

import lance
import numpy as np
import pyarrow as pa

from tomo_embed.loader import decode_frame_pixels, iter_lance_frames

SQLITE_FRAME_COLS = (
    "study_instance_uid, series_instance_uid, sop_instance_uid, instance_number, "
    "frame_number, slice_sort_index, rows, columns, samples_per_pixel, bits_allocated, "
    "pixel_representation, rescale_slope, rescale_intercept, window_center, window_width, file_path"
)


def _dir_stats(path: Path) -> tuple[int, int]:
    total_bytes = 0
    file_count = 0
    if not path.exists():
        return 0, 0
    for item in path.rglob("*"):
        if item.is_file():
            file_count += 1
            total_bytes += item.stat().st_size
    return total_bytes, file_count


def _summarize_ms(name: str, durations_sec: list[float], units_per_op: int) -> dict[str, Any]:
    ms = sorted(d * 1000.0 for d in durations_sec)
    total_sec = sum(durations_sec)
    p50 = statistics.median(ms) if ms else 0.0
    p95_idx = min(len(ms) - 1, round((len(ms) - 1) * 0.95)) if ms else 0
    p95 = ms[p95_idx] if ms else 0.0
    ops_per_sec = len(durations_sec) / total_sec if total_sec > 0 else 0.0
    return {
        "name": name,
        "samples": len(ms),
        "p50_ms": round(p50, 3),
        "p95_ms": round(p95, 3),
        "ops_per_sec": round(ops_per_sec, 2),
        "frames_per_sec": round(ops_per_sec * units_per_op, 1),
    }


def _lance_frames_schema() -> pa.Schema:
    return pa.schema(
        [
            pa.field("study_instance_uid", pa.string(), nullable=False),
            pa.field("series_instance_uid", pa.string(), nullable=False),
            pa.field("sop_instance_uid", pa.string(), nullable=False),
            pa.field("modality", pa.string(), nullable=False),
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
            pa.field("slice_location", pa.float64(), nullable=False),
            lance.blob_field("pixel_frame_blob", nullable=True, inline_size_threshold=4096),
        ]
    )


def _make_pixel_template(dim: int) -> bytearray:
    yy, xx = np.ogrid[:dim, :dim]
    center = dim * 0.5
    radius_sq = (dim * 0.25) ** 2
    img = np.where((xx - center) ** 2 + (yy - center) ** 2 <= radius_sq, 1100, 320).astype("<u2")
    return bytearray(img.tobytes())


def _write_lance_dataset(
    lance_dir: Path,
    total_frames: int,
    dim: int,
    base_template: bytearray,
    chunk_size: int = 256,
) -> float:
    schema = _lance_frames_schema()

    def _batch_iter() -> Any:
        for start in range(0, total_frames, chunk_size):
            end = min(total_frames, start + chunk_size)
            studies: list[str] = []
            series: list[str] = []
            sops: list[str] = []
            mods: list[str] = []
            insts: list[int] = []
            fnums: list[int] = []
            sorts: list[int] = []
            rows_col: list[int] = []
            cols_col: list[int] = []
            spp_col: list[int] = []
            bits_col: list[int] = []
            rep_col: list[int] = []
            slope_col: list[float] = []
            int_col: list[float] = []
            wc_col: list[float] = []
            ww_col: list[float] = []
            loc_col: list[float] = []
            blobs: list[bytes] = []

            for idx in range(start, end):
                st_idx = idx // 128
                sl_idx = idx % 128
                is_mr = st_idx % 2 == 1
                study_uid = f"1.2.826.0.1.3680043.10.9100.{st_idx}"
                series_uid = f"{study_uid}.1"
                sop_uid = f"{series_uid}.{sl_idx + 1}"

                buf = bytearray(base_template)
                buf[0] = (st_idx + sl_idx) & 0xFF
                buf[1] = 4

                studies.append(study_uid)
                series.append(series_uid)
                sops.append(sop_uid)
                mods.append("MR" if is_mr else "CT")
                insts.append(sl_idx + 1)
                fnums.append(1)
                sorts.append(sl_idx)
                rows_col.append(dim)
                cols_col.append(dim)
                spp_col.append(1)
                bits_col.append(16)
                rep_col.append(0)
                slope_col.append(1.0)
                int_col.append(0.0 if is_mr else -1024.0)
                wc_col.append(420.0 if is_mr else -600.0)
                ww_col.append(850.0 if is_mr else 1500.0)
                loc_col.append(-20.0 + sl_idx * 1.25)
                blobs.append(bytes(buf))

            yield pa.RecordBatch.from_arrays(
                [
                    pa.array(studies, type=pa.string()),
                    pa.array(series, type=pa.string()),
                    pa.array(sops, type=pa.string()),
                    pa.array(mods, type=pa.string()),
                    pa.array(insts, type=pa.int32()),
                    pa.array(fnums, type=pa.int32()),
                    pa.array(sorts, type=pa.int32()),
                    pa.array(rows_col, type=pa.int32()),
                    pa.array(cols_col, type=pa.int32()),
                    pa.array(spp_col, type=pa.int32()),
                    pa.array(bits_col, type=pa.int32()),
                    pa.array(rep_col, type=pa.int32()),
                    pa.array(slope_col, type=pa.float64()),
                    pa.array(int_col, type=pa.float64()),
                    pa.array(wc_col, type=pa.float64()),
                    pa.array(ww_col, type=pa.float64()),
                    pa.array(loc_col, type=pa.float64()),
                    lance.blob_array(blobs),
                ],
                schema=schema,
            )

    t0 = time.perf_counter()
    ds = lance.write_dataset(
        _batch_iter(),
        str(lance_dir),
        schema=schema,
        mode="create",
        data_storage_version="2.2",
        max_rows_per_file=max(total_frames, 1024),
    )
    ds.create_scalar_index("modality", index_type="BTREE", replace=True)
    return time.perf_counter() - t0


def _write_sqlite_flat(
    db_path: Path,
    raw_root: Path,
    total_frames: int,
    dim: int,
    base_template: bytearray,
) -> float:
    raw_root.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    conn = sqlite3.connect(db_path)
    try:
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute(
            """
            CREATE TABLE frames (
                id INTEGER PRIMARY KEY,
                study_instance_uid TEXT NOT NULL,
                series_instance_uid TEXT NOT NULL,
                sop_instance_uid TEXT NOT NULL,
                modality TEXT NOT NULL,
                instance_number INTEGER NOT NULL,
                frame_number INTEGER NOT NULL,
                slice_sort_index INTEGER NOT NULL,
                rows INTEGER NOT NULL,
                columns INTEGER NOT NULL,
                samples_per_pixel INTEGER NOT NULL,
                bits_allocated INTEGER NOT NULL,
                pixel_representation INTEGER NOT NULL,
                rescale_slope REAL NOT NULL,
                rescale_intercept REAL NOT NULL,
                window_center REAL NOT NULL,
                window_width REAL NOT NULL,
                slice_location REAL NOT NULL,
                file_path TEXT NOT NULL
            )
            """
        )
        rows_to_insert: list[tuple[Any, ...]] = []
        created_series_dirs: set[Path] = set()
        for idx in range(total_frames):
            st_idx = idx // 128
            sl_idx = idx % 128
            is_mr = st_idx % 2 == 1
            study_uid = f"1.2.826.0.1.3680043.10.9100.{st_idx}"
            series_uid = f"{study_uid}.1"
            sop_uid = f"{series_uid}.{sl_idx + 1}"

            series_dir = raw_root / study_uid / series_uid
            if series_dir not in created_series_dirs:
                series_dir.mkdir(parents=True, exist_ok=True)
                created_series_dirs.add(series_dir)

            buf = bytearray(base_template)
            buf[0] = (st_idx + sl_idx) & 0xFF
            buf[1] = 4

            file_path = series_dir / f"{sop_uid}.raw"
            file_path.write_bytes(buf)

            rows_to_insert.append(
                (
                    idx,
                    study_uid,
                    series_uid,
                    sop_uid,
                    "MR" if is_mr else "CT",
                    sl_idx + 1,
                    1,
                    sl_idx,
                    dim,
                    dim,
                    1,
                    16,
                    0,
                    1.0,
                    0.0 if is_mr else -1024.0,
                    420.0 if is_mr else -600.0,
                    850.0 if is_mr else 1500.0,
                    -20.0 + sl_idx * 1.25,
                    str(file_path),
                )
            )
        conn.executemany(
            "INSERT INTO frames VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            rows_to_insert,
        )
        conn.execute("CREATE INDEX idx_frames_mod_loc ON frames(modality, slice_location)")
        conn.commit()
    finally:
        conn.close()
    return time.perf_counter() - t0


def run_benchmark(
    frames: int = 2048,
    dim: int = 512,
    batch_size: int = 32,
    batches: int = 64,
    seed: int = 42,
    keep_dir: Path | None = None,
) -> dict[str, Any]:
    """Run an apples-to-apples Python DataLoader benchmark comparing Lance Blob V2 vs SQLite+files."""
    if frames <= 0 or dim < 16 or batch_size <= 0 or batches <= 0:
        raise ValueError("frames, batch_size, batches must be > 0 and dim >= 16")

    tmp_ctx: tempfile.TemporaryDirectory[str] | None = None
    if keep_dir is None:
        tmp_ctx = tempfile.TemporaryDirectory(prefix="tomo-py-bench-")
        root = Path(tmp_ctx.name)
    else:
        root = keep_dir
        root.mkdir(parents=True, exist_ok=True)

    try:
        lance_dir = root / "dicom_frames.lance"
        sqlite_db = root / "metadata.db"
        flat_dir = root / "flat_frames"

        template = _make_pixel_template(dim)
        lance_write_s = _write_lance_dataset(lance_dir, frames, dim, template)
        sqlite_write_s = _write_sqlite_flat(sqlite_db, flat_dir, frames, dim, template)

        lance_bytes, lance_files = _dir_stats(lance_dir)
        sqlite_bytes = sqlite_db.stat().st_size if sqlite_db.exists() else 0
        flat_bytes, flat_file_count = _dir_stats(flat_dir)
        sqlite_total_bytes = sqlite_bytes + flat_bytes
        sqlite_total_files = flat_file_count + 1

        ds = lance.dataset(str(lance_dir))
        sample_blob = ds.take_blobs("pixel_frame_blob", ids=[0])[0]
        if sample_blob is None:
            raise RuntimeError("expected non-null sample Blob V2 entry")
        with sample_blob as handle:
            first_len = len(handle.read())
        if first_len != dim * dim * 2:
            raise RuntimeError(f"unexpected Blob V2 size {first_len} != {dim * dim * 2}")

        conn = sqlite3.connect(sqlite_db)
        try:
            rng = random.Random(seed)
            eff_batch = min(batch_size, frames)
            sampled_batches = [rng.sample(range(frames), eff_batch) for _ in range(batches)]

            # Warmup 1 batch on each backend
            warm_ids = sampled_batches[0]
            warm_blobs = ds.take_blobs("pixel_frame_blob", ids=warm_ids)
            for b in warm_blobs:
                assert b is not None
                with b as h:
                    _ = decode_frame_pixels(h.read(), dim, dim, 1, 16, 0, 1.0, -1024.0)

            placeholders = ",".join("?" for _ in warm_ids)
            for row in conn.execute(
                f"SELECT {SQLITE_FRAME_COLS} FROM frames WHERE id IN ({placeholders})",
                warm_ids,
            ):
                raw = Path(row[15]).read_bytes()
                _ = decode_frame_pixels(raw, row[6], row[7], row[8], row[9], row[10], row[11], row[12])

            # 1. Shuffled random mini-batch benchmark: Lance take_blobs
            lance_batch_meta = ds.take(
                warm_ids,
                columns=[
                    "rows",
                    "columns",
                    "samples_per_pixel",
                    "bits_allocated",
                    "pixel_representation",
                    "rescale_slope",
                    "rescale_intercept",
                ],
            )
            assert lance_batch_meta.num_rows == len(warm_ids)

            d_lance_rand: list[float] = []
            lance_checksum = 0.0
            for batch_ids in sampled_batches:
                t0 = time.perf_counter()
                meta_tbl = ds.take(
                    batch_ids,
                    columns=[
                        "rows",
                        "columns",
                        "samples_per_pixel",
                        "bits_allocated",
                        "pixel_representation",
                        "rescale_slope",
                        "rescale_intercept",
                    ],
                )
                meta_dict = meta_tbl.to_pydict()
                blobs = ds.take_blobs("pixel_frame_blob", ids=batch_ids)
                arrays: list[np.ndarray] = []
                for idx, blob in enumerate(blobs):
                    assert blob is not None
                    with blob as handle:
                        raw = handle.read()
                    arr = decode_frame_pixels(
                        raw_bytes=raw,
                        rows=meta_dict["rows"][idx],
                        columns=meta_dict["columns"][idx],
                        samples_per_pixel=meta_dict["samples_per_pixel"][idx],
                        bits_allocated=meta_dict["bits_allocated"][idx],
                        pixel_representation=meta_dict["pixel_representation"][idx],
                        rescale_slope=meta_dict["rescale_slope"][idx],
                        rescale_intercept=meta_dict["rescale_intercept"][idx],
                    )
                    arrays.append(arr)
                stacked = np.stack(arrays, axis=0)
                lance_checksum += float(stacked[:, 0, 0].sum())
                d_lance_rand.append(time.perf_counter() - t0)

            # 2. Shuffled random mini-batch benchmark: SQLite + flat .raw files
            d_sqlite_rand: list[float] = []
            sqlite_checksum = 0.0
            for batch_ids in sampled_batches:
                t0 = time.perf_counter()
                ph = ",".join("?" for _ in batch_ids)
                cursor = conn.execute(
                    f"SELECT {SQLITE_FRAME_COLS} FROM frames WHERE id IN ({ph})",
                    batch_ids,
                )
                arrays = []
                for row in cursor:
                    raw = Path(row[15]).read_bytes()
                    arr = decode_frame_pixels(
                        raw_bytes=raw,
                        rows=row[6],
                        columns=row[7],
                        samples_per_pixel=row[8],
                        bits_allocated=row[9],
                        pixel_representation=row[10],
                        rescale_slope=row[11],
                        rescale_intercept=row[12],
                    )
                    arrays.append(arr)
                stacked = np.stack(arrays, axis=0)
                sqlite_checksum += float(stacked[:, 0, 0].sum())
                d_sqlite_rand.append(time.perf_counter() - t0)

            # 3. Full sequential epoch streaming comparison
            t0 = time.perf_counter()
            lance_seq_count = 0
            for _, px in iter_lance_frames(ds, batch_size=eff_batch):
                lance_seq_count += 1 if px.ndim == 2 else 0
            lance_seq_s = time.perf_counter() - t0
            assert lance_seq_count == frames

            t0 = time.perf_counter()
            sqlite_seq_count = 0
            for start in range(0, frames, eff_batch):
                cur = conn.execute(
                    f"SELECT {SQLITE_FRAME_COLS} FROM frames WHERE id >= ? AND id < ? ORDER BY id",
                    (start, start + eff_batch),
                )
                for row in cur:
                    raw = Path(row[15]).read_bytes()
                    px = decode_frame_pixels(
                        raw, row[6], row[7], row[8], row[9], row[10], row[11], row[12]
                    )
                    sqlite_seq_count += 1 if px.ndim == 2 else 0
            sqlite_seq_s = time.perf_counter() - t0
            assert sqlite_seq_count == frames

            # 4. Filtered metadata scan (0 pixel I/O)
            meta_iters = 20
            d_lance_meta: list[float] = []
            d_sqlite_meta: list[float] = []
            for _ in range(meta_iters):
                t0 = time.perf_counter()
                tbl = ds.scanner(
                    columns=["sop_instance_uid", "slice_location"],
                    filter="modality = 'CT' AND slice_location >= -40.0 AND slice_location <= 40.0",
                ).to_table()
                assert tbl.num_rows > 0
                d_lance_meta.append(time.perf_counter() - t0)

                t1 = time.perf_counter()
                rows_q = conn.execute(
                    "SELECT sop_instance_uid, slice_location FROM frames "
                    "WHERE modality = 'CT' AND slice_location >= -40.0 AND slice_location <= 40.0"
                ).fetchall()
                assert len(rows_q) == tbl.num_rows
                d_sqlite_meta.append(time.perf_counter() - t1)

        finally:
            conn.close()

        raw_pixel_bytes = frames * dim * dim * 2
        return {
            "frames": frames,
            "dim": dim,
            "batch_size": eff_batch,
            "batches": batches,
            "raw_pixel_mib": round(raw_pixel_bytes / (1024.0 * 1024.0), 2),
            "checksum_diff": abs(lance_checksum - sqlite_checksum),
            "lance": {
                "write_ms": round(lance_write_s * 1000.0, 1),
                "write_fps": round(frames / lance_write_s, 1),
                "disk_mib": round(lance_bytes / (1024.0 * 1024.0), 2),
                "file_count": lance_files,
                "seq_epoch_ms": round(lance_seq_s * 1000.0, 1),
                "seq_epoch_fps": round(frames / lance_seq_s, 1),
                "random_batch": _summarize_ms("pylance take_blobs mini-batch", d_lance_rand, eff_batch),
                "filtered_meta": _summarize_ms("pylance filtered metadata scan", d_lance_meta, 1),
            },
            "sqlite_flat": {
                "write_ms": round(sqlite_write_s * 1000.0, 1),
                "write_fps": round(frames / sqlite_write_s, 1),
                "disk_mib": round(sqlite_total_bytes / (1024.0 * 1024.0), 2),
                "file_count": sqlite_total_files,
                "seq_epoch_ms": round(sqlite_seq_s * 1000.0, 1),
                "seq_epoch_fps": round(frames / sqlite_seq_s, 1),
                "random_batch": _summarize_ms("SQLite + flat .raw mini-batch", d_sqlite_rand, eff_batch),
                "filtered_meta": _summarize_ms("SQLite filtered metadata query", d_sqlite_meta, 1),
            },
        }
    finally:
        if tmp_ctx is not None:
            tmp_ctx.cleanup()


def format_markdown_report(report: dict[str, Any]) -> str:
    l_res = report["lance"]
    s_res = report["sqlite_flat"]
    lines = [
        "# Python ML DataLoader Head-to-Head Benchmark",
        "",
        f"- Dataset: **{report['frames']} frames** (`{report['dim']}x{report['dim']}` 16-bit LE = **{report['raw_pixel_mib']:.1f} MiB** raw pixels)",
        f"- Mini-batch workload: `batch_size={report['batch_size']}`, `batches={report['batches']}` (`{report['batch_size'] * report['batches']}` sampled frames -> float32 NumPy batch tensors)",
        "",
        "| Metric | Lance v2.2 Blob V2 (`pylance`) | SQLite + Flat `.raw` Files | Delta / Ratio |",
        "| --- | ---: | ---: | ---: |",
        f"| Write / Ingest Time (ms) | **{l_res['write_ms']:.1f}** ({l_res['write_fps']:.0f} fps) | {s_res['write_ms']:.1f} ({s_res['write_fps']:.0f} fps) | {s_res['write_ms'] / max(l_res['write_ms'], 0.01):.2f}x |",
        f"| Total Files on Disk | **{l_res['file_count']}** | {s_res['file_count']} | {s_res['file_count'] / max(l_res['file_count'], 1):.1f}x fewer files |",
        f"| Total Disk Footprint (MiB) | **{l_res['disk_mib']:.2f}** | {s_res['disk_mib']:.2f} | {l_res['disk_mib'] - s_res['disk_mib']:+.2f} MiB |",
        f"| Random Mini-Batch p50 (ms) | **{l_res['random_batch']['p50_ms']:.2f}** ({l_res['random_batch']['frames_per_sec']:.0f} fps) | {s_res['random_batch']['p50_ms']:.2f} ({s_res['random_batch']['frames_per_sec']:.0f} fps) | {s_res['random_batch']['p50_ms'] / max(l_res['random_batch']['p50_ms'], 0.001):.2f}x |",
        f"| Random Mini-Batch p95 (ms) | **{l_res['random_batch']['p95_ms']:.2f}** | {s_res['random_batch']['p95_ms']:.2f} | {s_res['random_batch']['p95_ms'] / max(l_res['random_batch']['p95_ms'], 0.001):.2f}x |",
        f"| Full Sequential Epoch (ms) | **{l_res['seq_epoch_ms']:.1f}** ({l_res['seq_epoch_fps']:.0f} fps) | {s_res['seq_epoch_ms']:.1f} ({s_res['seq_epoch_fps']:.0f} fps) | {s_res['seq_epoch_ms'] / max(l_res['seq_epoch_ms'], 0.01):.2f}x |",
        f"| Filtered Metadata Scan p50 (ms) | **{l_res['filtered_meta']['p50_ms']:.2f}** | {s_res['filtered_meta']['p50_ms']:.2f} | {s_res['filtered_meta']['p50_ms'] / max(l_res['filtered_meta']['p50_ms'], 0.001):.2f}x |",
    ]
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Benchmark pylance Blob V2 vs SQLite + flat per-frame files for medical imaging ML DataLoaders."
    )
    parser.add_argument("--frames", type=int, default=2048, help="Number of 16-bit frames (default: 2048)")
    parser.add_argument("--dim", type=int, default=512, help="Frame width/height (default: 512)")
    parser.add_argument("--batch-size", type=int, default=32, help="Mini-batch size (default: 32)")
    parser.add_argument("--batches", type=int, default=64, help="Random batches to sample (default: 64)")
    parser.add_argument("--seed", type=int, default=42, help="PRNG seed for batch sampling")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional JSON output path")
    args = parser.parse_args()

    report = run_benchmark(
        frames=args.frames,
        dim=args.dim,
        batch_size=args.batch_size,
        batches=args.batches,
        seed=args.seed,
    )
    print(format_markdown_report(report))
    if args.json_out is not None:
        args.json_out.write_text(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
