# OHIF v3 + Tomo DICOMweb Interop Example

Run an **OHIF Viewer v3** container connected directly to **Tomo** via QIDO-RS, WADO-RS (`BulkDataURI` + streaming frames + `/rendered` thumbnails), WADO-URI, and STOW-RS.

## Quickstart

```bash
cd examples/ohif-v3
docker compose up -d
```

- **OHIF v3 Viewer**: <http://localhost:3000> (preloaded with Tomo's seeded 3D Chest CT + Lung-RADS SR + RUL Nodule SEG and Brain MRI phantoms)
- **Tomo Workstation & DICOMweb API**: <http://127.0.0.1:8090>

## Configured DICOMweb Capabilities (`app-config.js`)

- `qidoRoot` & `wadoRoot`: `http://localhost:8090/dicomweb`
- `wadoUriRoot`: `http://localhost:8090/wado`
- `bulkDataURI: { enabled: true }`: Resolves pixel data via PS3.18 `"7FE00010": { "BulkDataURI": ".../bulkdata/7FE00010" }`
- `supportsWildcard: true`, `supportsFuzzyMatching: true`, `qidoSupportsIncludeField: true`
- `omitQuotationForMultipartRequest: true`

> Wait for the `tomo` service to pass `/healthz` before opening <http://localhost:3000>. To rebuild Tomo locally instead of pulling the prebuilt image, pass `docker compose up -d --build`.
