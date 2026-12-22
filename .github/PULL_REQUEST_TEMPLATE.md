## Summary

<!-- Briefly describe what this PR changes and why. -->

## Related Issue

<!-- e.g. Fixes #123 -->

## Verification Checklist

- [ ] No real PHI/PII or un-anonymized patient DICOM files are included.
- [ ] Viewer changes keep state/caches strictly in RAM (zero `localStorage`, `sessionStorage`, `IndexedDB`, or Cache Storage).
- [ ] Rust changes pass `cargo test --locked` and `cargo clippy --all-targets --locked -- -D warnings`.
- [ ] Frontend changes pass `npm run typecheck`, `npm run build`, and `npm test` under `web/`.
- [ ] Documentation or website updates (`site/`, `docs/`, `README.md`) are included if user-facing behavior changed.
