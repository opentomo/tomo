"""Unit tests for the Python ML DataLoader head-to-head benchmark."""

from __future__ import annotations

from tomo_embed.bench import format_markdown_report, run_benchmark


def test_python_dataloader_bench_smoke() -> None:
    report = run_benchmark(frames=32, dim=32, batch_size=8, batches=4, seed=7)
    assert report["frames"] == 32
    assert report["dim"] == 32
    assert report["lance"]["file_count"] > 0
    assert report["sqlite_flat"]["file_count"] == 33
    assert report["lance"]["random_batch"]["frames_per_sec"] > 0.0
    assert report["sqlite_flat"]["random_batch"]["frames_per_sec"] > 0.0
    assert report["checksum_diff"] < 1e-3
    md = format_markdown_report(report)
    assert "Lance v2.2 Blob V2" in md
    assert "SQLite + Flat" in md
