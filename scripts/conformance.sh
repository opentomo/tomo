#!/usr/bin/env bash
set -euo pipefail

# Cross-vendor DICOM, IHE, and Protobuf conformance suite for Tomo.
#
# Pillars verified:
#   1. Protobuf schema lint (`buf lint proto`)
#   2. DCMTK DIMSE interop (C-ECHO, C-STORE across 4 transfer syntaxes,
#      Study-Root & Patient-Root C-FIND, C-GET + dcmftest, 2-hop C-MOVE,
#      and --dimse-strict-ae calling-AE rejection)
#   3. DCMTK Modality Worklist (`wlmscpfs` — IHE RAD SWF.b)
#   4. BCP 195 TLS / mTLS DIMSE (`openssl` + `echoscu +tls`)
#   5. David Clunie's `dciodvfy` (`dicom3tools`) IOD validation across
#      CT, MR, SEG, SR (TID 1500), GSPS, Secondary Capture, and PS3.15 de-id
#   6. Live Orthanc cross-PACS interop (C-STORE both ways, STOW-RS,
#      peer probes, and cross-vendor C-MOVE prior prefetch)

TOMO_BIN="${TOMO_BIN:-./target/debug/tomo}"
HTTP_PORT="${TOMO_HTTP_PORT:-18090}"
DIMSE_PORT="${TOMO_DIMSE_PORT:-11112}"
STRICT_HTTP_PORT="${TOMO_STRICT_HTTP_PORT:-18091}"
STRICT_DIMSE_PORT="${TOMO_STRICT_DIMSE_PORT:-11113}"
TLS_HTTP_PORT="${TOMO_TLS_HTTP_PORT:-18092}"
TLS_DIMSE_PORT="${TOMO_TLS_DIMSE_PORT:-11114}"
MOVESCP_PORT="${TOMO_MOVESCP_PORT:-11115}"
MWL_PORT="${TOMO_MWL_PORT:-11116}"
ORTHANC_HTTP_PORT="${ORTHANC_HTTP_PORT:-18042}"
ORTHANC_DIMSE_PORT="${ORTHANC_DIMSE_PORT:-14242}"
ORTHANC_IMAGE="${ORTHANC_IMAGE:-orthancteam/orthanc:26.12.0}"

CT_STUDY_UID="1.2.826.0.1.3680043.10.5432.1001"
CT_SERIES_UID="1.2.826.0.1.3680043.10.5432.1001.1"
CT_SR_SERIES_UID="1.2.826.0.1.3680043.10.5432.1001.2"
CT_SEG_SERIES_UID="1.2.826.0.1.3680043.10.5432.1001.3"
MR_STUDY_UID="1.2.826.0.1.3680043.10.5432.2001"
MR_SERIES_UID="1.2.826.0.1.3680043.10.5432.2001.1"

WORKDIR="$(mktemp -d -t tomo-conformance-XXXXXX)"
PIDS=()
ORTHANC_NAME="tomo-conformance-orthanc-$$"

cleanup() {
  local exit_code=$?
  for pid in "${PIDS[@]:-}"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  if command -v docker >/dev/null 2>&1; then
    if [ "$exit_code" -ne 0 ] && docker ps -a --format '{{.Names}}' 2>/dev/null | grep -qx "$ORTHANC_NAME"; then
      echo "=== docker logs $ORTHANC_NAME ===" >&2
      docker logs --tail 60 "$ORTHANC_NAME" >&2 || true
    fi
    docker rm -f "$ORTHANC_NAME" >/dev/null 2>&1 || true
  fi
  if [ "$exit_code" -ne 0 ]; then
    echo "--- Conformance script failed (exit $exit_code); server logs ---" >&2
    for log in "$WORKDIR"/*.log; do
      if [ -f "$log" ]; then
        echo "=== $log ===" >&2
        tail -n 60 "$log" >&2 || true
      fi
    done
  fi
  rm -rf "$WORKDIR"
  exit "$exit_code"
}
trap cleanup EXIT

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "ERROR: required command '$1' not found in PATH" >&2
    exit 1
  fi
}

wait_http() {
  local url="$1"
  local label="$2"
  local tries="${3:-60}"
  for _ in $(seq 1 "$tries"); do
    if curl -sf "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "ERROR: timed out waiting for $label at $url" >&2
  return 1
}

wait_tcp() {
  local host="$1"
  local port="$2"
  local label="$3"
  local tries="${4:-30}"
  for _ in $(seq 1 "$tries"); do
    if (echo >/dev/tcp/"$host"/"$port") >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "ERROR: timed out waiting for TCP $label at $host:$port" >&2
  return 1
}

for cmd in buf curl jq openssl echoscu storescu findscu getscu movescu storescp dcmconv dcmcrle dcmftest dcmodify dump2dcm wlmscpfs dciodvfy docker; do
  require_cmd "$cmd"
done

if [ ! -x "$TOMO_BIN" ]; then
  echo "ERROR: tomo binary not found or not executable at $TOMO_BIN (run cargo build --locked)" >&2
  exit 1
fi

echo "================================================================"
echo "Pillar 1: Protobuf Lint (buf lint proto)"
echo "================================================================"
buf lint proto
echo "PASS: buf lint proto"

echo "================================================================"
echo "Starting primary Tomo instance (HTTP :$HTTP_PORT, DIMSE :$DIMSE_PORT)"
echo "================================================================"
mkdir -p "$WORKDIR/data-main" "$WORKDIR/spool-main" "$WORKDIR/movescp-out" "$WORKDIR/cget-out" "$WORKDIR/ts-test" "$WORKDIR/iod" "$WORKDIR/mwl" "$WORKDIR/tls" "$WORKDIR/orthanc"

"$TOMO_BIN" \
  --seed-on-start \
  --host 127.0.0.1 \
  --port "$HTTP_PORT" \
  --dimse-host 127.0.0.1 \
  --dimse-port "$DIMSE_PORT" \
  --dimse-ae-title TOMO \
  --dimse-move-dest "DCMTKSCP=127.0.0.1:$MOVESCP_PORT" \
  --ingest-mode both \
  --spool-dir "$WORKDIR/spool-main" \
  --data-dir "$WORKDIR/data-main" \
  >"$WORKDIR/tomo-main.log" 2>&1 &
PIDS+=($!)
wait_http "http://127.0.0.1:$HTTP_PORT/healthz" "primary tomo HTTP"
wait_tcp "127.0.0.1" "$DIMSE_PORT" "primary tomo DIMSE"

# Verify seeded phantoms are indexed.
curl -sf "http://127.0.0.1:$HTTP_PORT/api/stats" | jq -e '.series_dataset.row_count == 4 and .frames_dataset.row_count == 128' >/dev/null

# Export one CT instance to use across DCMTK transfer syntax tests.
CT_FIRST_SOP="$(curl -sf "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$CT_STUDY_UID/series/$CT_SERIES_UID/instances" | jq -r '.[0]["00080018"]["Value"][0]')"
test -n "$CT_FIRST_SOP" && test "$CT_FIRST_SOP" != "null"
curl -sf -H "Accept: application/dicom" \
  "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$CT_STUDY_UID/series/$CT_SERIES_UID/instances/$CT_FIRST_SOP" \
  -o "$WORKDIR/ts-test/base.dcm"
dcmftest "$WORKDIR/ts-test/base.dcm" | grep -q '^yes:'

echo "================================================================"
echo "Pillar 2: DCMTK DIMSE Interoperability"
echo "================================================================"

echo "--- 2a. C-ECHO ---"
echoscu -aet DCMTK_SCU -aec TOMO 127.0.0.1 "$DIMSE_PORT"
echo "PASS: echoscu"

echo "--- 2b. C-STORE across 4 transfer syntaxes ---"
# 1) Explicit VR Little Endian
cp "$WORKDIR/ts-test/base.dcm" "$WORKDIR/ts-test/evrle-src.dcm"
dcmodify -nb -m "(0020,000D)=2.25.7100001" -m "(0020,000E)=2.25.7100001.1" -m "(0008,0018)=2.25.7100001.1.1" -m "(0010,0020)=TS-PAT-EVRLE" "$WORKDIR/ts-test/evrle-src.dcm"
dcmconv +te "$WORKDIR/ts-test/evrle-src.dcm" "$WORKDIR/ts-test/evrle.dcm"
storescu -aet DCMTK_SCU -aec TOMO -xe 127.0.0.1 "$DIMSE_PORT" "$WORKDIR/ts-test/evrle.dcm"

# 2) Implicit VR Little Endian
cp "$WORKDIR/ts-test/base.dcm" "$WORKDIR/ts-test/ivrle-src.dcm"
dcmodify -nb -m "(0020,000D)=2.25.7100002" -m "(0020,000E)=2.25.7100002.1" -m "(0008,0018)=2.25.7100002.1.1" -m "(0010,0020)=TS-PAT-IVRLE" "$WORKDIR/ts-test/ivrle-src.dcm"
dcmconv +ti "$WORKDIR/ts-test/ivrle-src.dcm" "$WORKDIR/ts-test/ivrle.dcm"
storescu -aet DCMTK_SCU -aec TOMO -xi 127.0.0.1 "$DIMSE_PORT" "$WORKDIR/ts-test/ivrle.dcm"

# 3) RLE Lossless
cp "$WORKDIR/ts-test/base.dcm" "$WORKDIR/ts-test/rle-src.dcm"
dcmodify -nb -m "(0020,000D)=2.25.7100003" -m "(0020,000E)=2.25.7100003.1" -m "(0008,0018)=2.25.7100003.1.1" -m "(0010,0020)=TS-PAT-RLE" "$WORKDIR/ts-test/rle-src.dcm"
dcmcrle "$WORKDIR/ts-test/rle-src.dcm" "$WORKDIR/ts-test/rle.dcm"
storescu -aet DCMTK_SCU -aec TOMO -xr 127.0.0.1 "$DIMSE_PORT" "$WORKDIR/ts-test/rle.dcm"

# 4) Deflated Explicit VR Little Endian
cp "$WORKDIR/ts-test/base.dcm" "$WORKDIR/ts-test/deflated-src.dcm"
dcmodify -nb -m "(0020,000D)=2.25.7100004" -m "(0020,000E)=2.25.7100004.1" -m "(0008,0018)=2.25.7100004.1.1" -m "(0010,0020)=TS-PAT-DEFL" "$WORKDIR/ts-test/deflated-src.dcm"
dcmconv +td "$WORKDIR/ts-test/deflated-src.dcm" "$WORKDIR/ts-test/deflated.dcm"
storescu -aet DCMTK_SCU -aec TOMO -xd 127.0.0.1 "$DIMSE_PORT" "$WORKDIR/ts-test/deflated.dcm"

# Flush async spool so all 4 C-STORE studies are committed into Lance before querying.
curl -sf -X POST "http://127.0.0.1:$HTTP_PORT/api/gateway/spool/flush" >/dev/null || true
for uid in 2.25.7100001 2.25.7100002 2.25.7100003 2.25.7100004; do
  count="0"
  for _ in $(seq 1 15); do
    count="$(curl -sf "http://127.0.0.1:$HTTP_PORT/dicomweb/studies?StudyInstanceUID=$uid" | jq 'length')"
    if [ "$count" = "1" ]; then
      break
    fi
    sleep 1
  done
  if [ "$count" != "1" ]; then
    echo "ERROR: expected study $uid ingested via C-STORE, got count=$count" >&2
    exit 1
  fi
done
echo "PASS: storescu across Explicit VR LE, Implicit VR LE, RLE Lossless, and Deflated Explicit VR LE"

echo "--- 2c. C-FIND (Study-Root -S and Patient-Root -P) ---"
findscu -S -aet DCMTK_SCU -aec TOMO 127.0.0.1 "$DIMSE_PORT" \
  -k QueryRetrieveLevel=STUDY -k StudyInstanceUID="$CT_STUDY_UID" -k PatientID \
  >"$WORKDIR/find-study.log" 2>&1
grep -q "$CT_STUDY_UID" "$WORKDIR/find-study.log"

findscu -P -aet DCMTK_SCU -aec TOMO 127.0.0.1 "$DIMSE_PORT" \
  -k QueryRetrieveLevel=STUDY -k StudyInstanceUID="$MR_STUDY_UID" -k PatientID \
  >"$WORKDIR/find-patient.log" 2>&1
grep -q "$MR_STUDY_UID" "$WORKDIR/find-patient.log"
echo "PASS: findscu (-S and -P)"

echo "--- 2d. C-GET + dcmftest ---"
getscu -S -aet DCMTK_SCU -aec TOMO -od "$WORKDIR/cget-out" 127.0.0.1 "$DIMSE_PORT" \
  -k QueryRetrieveLevel=IMAGE -k StudyInstanceUID="$CT_STUDY_UID" -k SeriesInstanceUID="$CT_SERIES_UID" -k SOPInstanceUID="$CT_FIRST_SOP" \
  >"$WORKDIR/cget.log" 2>&1
CGET_FILE="$(find "$WORKDIR/cget-out" -type f | head -n 1)"
test -n "$CGET_FILE"
dcmftest "$CGET_FILE" | grep -q '^yes:'
echo "PASS: getscu + dcmftest"

echo "--- 2e. 2-hop C-MOVE to external DCMTK storescp ---"
storescp -aet DCMTKSCP -od "$WORKDIR/movescp-out" "$MOVESCP_PORT" >"$WORKDIR/movescp.log" 2>&1 &
MOVESCP_PID=$!
PIDS+=($MOVESCP_PID)
wait_tcp "127.0.0.1" "$MOVESCP_PORT" "DCMTK storescp"

movescu -S -aet DCMTK_SCU -aec TOMO -aem DCMTKSCP 127.0.0.1 "$DIMSE_PORT" \
  -k QueryRetrieveLevel=IMAGE -k StudyInstanceUID="$CT_STUDY_UID" -k SeriesInstanceUID="$CT_SERIES_UID" -k SOPInstanceUID="$CT_FIRST_SOP" \
  >"$WORKDIR/movescu.log" 2>&1

MOVED_FILE=""
for _ in $(seq 1 15); do
  MOVED_FILE="$(find "$WORKDIR/movescp-out" -type f | head -n 1 || true)"
  if [ -n "$MOVED_FILE" ]; then
    break
  fi
  sleep 1
done
test -n "$MOVED_FILE"
dcmftest "$MOVED_FILE" | grep -q '^yes:'
kill "$MOVESCP_PID" 2>/dev/null || true
wait "$MOVESCP_PID" 2>/dev/null || true
echo "PASS: 2-hop movescu -> storescp"

echo "--- 2f. --dimse-strict-ae & allowed calling AE rejection ---"
mkdir -p "$WORKDIR/data-strict"
"$TOMO_BIN" \
  --host 127.0.0.1 \
  --port "$STRICT_HTTP_PORT" \
  --dimse-host 127.0.0.1 \
  --dimse-port "$STRICT_DIMSE_PORT" \
  --dimse-ae-title TOMO \
  --dimse-strict-ae \
  --dimse-allowed-calling-ae ALLOWED_SCU \
  --data-dir "$WORKDIR/data-strict" \
  >"$WORKDIR/tomo-strict.log" 2>&1 &
STRICT_PID=$!
PIDS+=($STRICT_PID)
wait_http "http://127.0.0.1:$STRICT_HTTP_PORT/healthz" "strict-AE tomo HTTP"
wait_tcp "127.0.0.1" "$STRICT_DIMSE_PORT" "strict-AE tomo DIMSE"

echoscu -aet ALLOWED_SCU -aec TOMO 127.0.0.1 "$STRICT_DIMSE_PORT"
if echoscu -aet ROGUE_SCU -aec TOMO 127.0.0.1 "$STRICT_DIMSE_PORT" >/dev/null 2>&1; then
  echo "ERROR: expected unauthorized calling AE ROGUE_SCU to be rejected" >&2
  exit 1
fi
if echoscu -aet ALLOWED_SCU -aec WRONG_AE 127.0.0.1 "$STRICT_DIMSE_PORT" >/dev/null 2>&1; then
  echo "ERROR: expected mismatched called AE WRONG_AE to be rejected under --dimse-strict-ae" >&2
  exit 1
fi
kill "$STRICT_PID" 2>/dev/null || true
wait "$STRICT_PID" 2>/dev/null || true
echo "PASS: --dimse-strict-ae & calling AE allowlist enforcement"

echo "================================================================"
echo "Pillar 3: DCMTK Modality Worklist (wlmscpfs — IHE RAD SWF.b)"
echo "================================================================"
mkdir -p "$WORKDIR/mwl/MWLSCP"
: >"$WORKDIR/mwl/MWLSCP/lockfile"
cat >"$WORKDIR/mwl/item1.dump" <<'EOF'
(0008,0005) CS [ISO_IR 192]
(0008,0050) SH [ACC-MWL-001]
(0008,0090) PN [Ref^Physician]
(0010,0010) PN [Worklist^TestPatient]
(0010,0020) LO [MWL-PAT-42]
(0010,0030) DA [19850615]
(0010,0040) CS [O]
(0020,000D) UI [2.25.99110022]
(0032,1060) LO [CT Chest w/ Contrast]
(0040,1001) SH [RP-42]
(0040,0100) SQ
  (fffe,e000) na
    (0008,0060) CS [CT]
    (0040,0001) AE [CT_SCANNER_1]
    (0040,0002) DA [20261224]
    (0040,0003) TM [093000]
    (0040,0007) LO [Chest CT SPS]
    (0040,0009) SH [SPS-42]
  (fffe,e00d) na
(fffe,e0dd) na
EOF
dump2dcm "$WORKDIR/mwl/item1.dump" "$WORKDIR/mwl/MWLSCP/item1.wl"
wlmscpfs -dfp "$WORKDIR/mwl" "$MWL_PORT" >"$WORKDIR/wlmscpfs.log" 2>&1 &
MWL_PID=$!
PIDS+=($MWL_PID)
wait_tcp "127.0.0.1" "$MWL_PORT" "DCMTK wlmscpfs"

curl -sf -X POST -H "Content-Type: application/json" \
  -d "{\"ae_title\":\"MWLSCP\",\"endpoint\":\"127.0.0.1:$MWL_PORT\"}" \
  "http://127.0.0.1:$HTTP_PORT/api/gateway/peers" >/dev/null

MWL_RESP="$(curl -sf -X POST -H "Content-Type: application/json" \
  -d '{"source_ae":"MWLSCP","modality":"CT","patient_id":"MWL-PAT-42"}' \
  "http://127.0.0.1:$HTTP_PORT/api/gateway/mwl/query")"
echo "$MWL_RESP" | jq -e '
  .source_ae == "MWLSCP" and
  .count == 1 and
  .items[0].patient_id == "MWL-PAT-42" and
  .items[0].accession_number == "ACC-MWL-001" and
  .items[0].modality == "CT" and
  .items[0].scheduled_station_ae == "CT_SCANNER_1"
' >/dev/null
kill "$MWL_PID" 2>/dev/null || true
wait "$MWL_PID" 2>/dev/null || true
echo "PASS: wlmscpfs MWL query (IHE RAD SWF.b)"

echo "================================================================"
echo "Pillar 4: BCP 195 TLS / mTLS DIMSE (PS3.15 Annex B)"
echo "================================================================"
cat >"$WORKDIR/tls/server.ext" <<'EOF'
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
EOF
cat >"$WORKDIR/tls/client.ext" <<'EOF'
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=clientAuth
EOF
cat >"$WORKDIR/tls/ca.ext" <<'EOF'
basicConstraints=critical,CA:TRUE
keyUsage=critical,keyCertSign,cRLSign
EOF

# Trusted CA + server + client
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -keyout "$WORKDIR/tls/ca.key" -out "$WORKDIR/tls/ca.crt" \
  -subj "/CN=Tomo Conformance Test CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" >/dev/null
openssl req -newkey rsa:2048 -nodes -keyout "$WORKDIR/tls/server.key" -out "$WORKDIR/tls/server.csr" \
  -subj "/CN=localhost" >/dev/null
openssl x509 -req -in "$WORKDIR/tls/server.csr" -CA "$WORKDIR/tls/ca.crt" -CAkey "$WORKDIR/tls/ca.key" -CAcreateserial \
  -out "$WORKDIR/tls/server.crt" -days 2 -extfile "$WORKDIR/tls/server.ext" >/dev/null
openssl req -newkey rsa:2048 -nodes -keyout "$WORKDIR/tls/client.key" -out "$WORKDIR/tls/client.csr" \
  -subj "/CN=conformance-scu" >/dev/null
openssl x509 -req -in "$WORKDIR/tls/client.csr" -CA "$WORKDIR/tls/ca.crt" -CAkey "$WORKDIR/tls/ca.key" -CAcreateserial \
  -out "$WORKDIR/tls/client.crt" -days 2 -extfile "$WORKDIR/tls/client.ext" >/dev/null

# Untrusted CA + untrusted client
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -keyout "$WORKDIR/tls/bad-ca.key" -out "$WORKDIR/tls/bad-ca.crt" \
  -subj "/CN=Untrusted Test CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" >/dev/null
openssl req -newkey rsa:2048 -nodes -keyout "$WORKDIR/tls/bad-client.key" -out "$WORKDIR/tls/bad-client.csr" \
  -subj "/CN=untrusted-scu" >/dev/null
openssl x509 -req -in "$WORKDIR/tls/bad-client.csr" -CA "$WORKDIR/tls/bad-ca.crt" -CAkey "$WORKDIR/tls/bad-ca.key" -CAcreateserial \
  -out "$WORKDIR/tls/bad-client.crt" -days 2 -extfile "$WORKDIR/tls/client.ext" >/dev/null

mkdir -p "$WORKDIR/data-tls"
"$TOMO_BIN" \
  --host 127.0.0.1 \
  --port "$TLS_HTTP_PORT" \
  --dimse-host 127.0.0.1 \
  --dimse-port "$TLS_DIMSE_PORT" \
  --dimse-ae-title TOMO \
  --dimse-tls-cert "$WORKDIR/tls/server.crt" \
  --dimse-tls-key "$WORKDIR/tls/server.key" \
  --dimse-tls-client-ca "$WORKDIR/tls/ca.crt" \
  --data-dir "$WORKDIR/data-tls" \
  >"$WORKDIR/tomo-tls.log" 2>&1 &
TLS_PID=$!
PIDS+=($TLS_PID)
wait_http "http://127.0.0.1:$TLS_HTTP_PORT/healthz" "TLS/mTLS tomo HTTP"
wait_tcp "127.0.0.1" "$TLS_DIMSE_PORT" "TLS/mTLS tomo DIMSE"

# Valid mTLS client succeeds
echoscu -aet TLS_SCU -aec TOMO \
  +tls "$WORKDIR/tls/client.key" "$WORKDIR/tls/client.crt" \
  +cf "$WORKDIR/tls/ca.crt" \
  -rc \
  localhost "$TLS_DIMSE_PORT"

# Untrusted client cert must fail
if echoscu -aet TLS_SCU -aec TOMO \
  +tls "$WORKDIR/tls/bad-client.key" "$WORKDIR/tls/bad-client.crt" \
  +cf "$WORKDIR/tls/ca.crt" \
  -rc \
  localhost "$TLS_DIMSE_PORT" >/dev/null 2>&1; then
  echo "ERROR: expected untrusted mTLS client cert to be rejected" >&2
  exit 1
fi

# Plaintext echoscu must fail
if echoscu -aet TLS_SCU -aec TOMO 127.0.0.1 "$TLS_DIMSE_PORT" >/dev/null 2>&1; then
  echo "ERROR: expected plaintext echoscu against TLS/mTLS listener to fail" >&2
  exit 1
fi

kill "$TLS_PID" 2>/dev/null || true
wait "$TLS_PID" 2>/dev/null || true
echo "PASS: BCP 195 TLS / mTLS DIMSE"

echo "================================================================"
echo "Pillar 5: David Clunie's dciodvfy (dicom3tools) IOD Validation"
echo "================================================================"
# Create Secondary Capture in primary Tomo and export pixel-bearing objects via WADO-RS.
SC_JSON="$(curl -sf -X POST -H "Content-Type: application/json" \
  -d '{"series_description":"Conformance SC","banner_text":"CT REVIEW","window":"-600,1500"}' \
  "http://127.0.0.1:$HTTP_PORT/api/studies/$CT_STUDY_UID/series/$CT_SERIES_UID/secondary-capture")"
SC_SERIES_UID="$(echo "$SC_JSON" | jq -r '.sc_series_instance_uid')"
SC_SOP_UID="$(echo "$SC_JSON" | jq -r '.sc_sop_instance_uid')"

MR_FIRST_SOP="$(curl -sf "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$MR_STUDY_UID/series/$MR_SERIES_UID/instances" | jq -r '.[0]["00080018"]["Value"][0]')"
SEG_SOP="$(curl -sf "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$CT_STUDY_UID/series/$CT_SEG_SERIES_UID/instances" | jq -r '.[0]["00080018"]["Value"][0]')"

curl -sf -H "Accept: application/dicom" "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$CT_STUDY_UID/series/$CT_SERIES_UID/instances/$CT_FIRST_SOP" -o "$WORKDIR/iod/ct.dcm"
curl -sf -H "Accept: application/dicom" "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$MR_STUDY_UID/series/$MR_SERIES_UID/instances/$MR_FIRST_SOP" -o "$WORKDIR/iod/mr.dcm"
curl -sf -H "Accept: application/dicom" "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$CT_STUDY_UID/series/$CT_SEG_SERIES_UID/instances/$SEG_SOP" -o "$WORKDIR/iod/seg.dcm"
curl -sf -H "Accept: application/dicom" "http://127.0.0.1:$HTTP_PORT/dicomweb/studies/$CT_STUDY_UID/series/$SC_SERIES_UID/instances/$SC_SOP_UID" -o "$WORKDIR/iod/sc.dcm"

# Export non-pixel objects (SR, TID 1500 SR, GSPS) via conformance_test generator hook.
TOMO_CONFORMANCE_IOD_DIR="$WORKDIR/iod" cargo test --locked --test conformance_test -- ihe_rad_air_iod_conformance_ct_seg_sr_gsps_sc --exact

# Generate PS3.15 de-identified copy of CT.
"$TOMO_BIN" deid "$WORKDIR/iod/ct.dcm" --output "$WORKDIR/iod/deid-out" --profile retain_longitudinal_dates --salt conformance-salt --json >/dev/null
DEID_FILE="$(find "$WORKDIR/iod/deid-out" -name '*.dcm' | head -n 1)"
cp "$DEID_FILE" "$WORKDIR/iod/ct_deid.dcm"

IOD_FAIL=0
for name in ct mr seg sr sr_tid1500 gsps sc ct_deid; do
  f="$WORKDIR/iod/${name}.dcm"
  echo "--- Checking $name.dcm ---"
  dcmftest "$f" | grep -q '^yes:'
  out="$(dciodvfy "$f" 2>&1 || true)"
  if echo "$out" | grep -qE '^Error -'; then
    echo "FAIL: dciodvfy reported errors for $name.dcm:" >&2
    echo "$out" | grep -E '^(Error|Warning) -' >&2 || echo "$out" >&2
    IOD_FAIL=1
  else
    echo "OK: dciodvfy $name.dcm (0 errors)"
  fi
done
if [ "$IOD_FAIL" -ne 0 ]; then
  exit 1
fi
if command -v dcsrdump >/dev/null 2>&1; then
  dcsrdump "$WORKDIR/iod/sr.dcm" >/dev/null
  dcsrdump "$WORKDIR/iod/sr_tid1500.dcm" >/dev/null
  echo "OK: dcsrdump sr.dcm & sr_tid1500.dcm"
fi
echo "PASS: dciodvfy IOD validation across all 8 objects"

echo "================================================================"
echo "Pillar 6: Live Orthanc Cross-PACS Interop ($ORTHANC_IMAGE)"
echo "================================================================"
docker run -d --name "$ORTHANC_NAME" --network host \
  -e DICOM_WEB_PLUGIN_ENABLED=true \
  -e ORTHANC__NAME=ORTHANC \
  -e ORTHANC__DICOM_AET=ORTHANC \
  -e "ORTHANC__DICOM_PORT=$ORTHANC_DIMSE_PORT" \
  -e "ORTHANC__HTTP_PORT=$ORTHANC_HTTP_PORT" \
  -e ORTHANC__REMOTE_ACCESS_ALLOWED=true \
  -e ORTHANC__AUTHENTICATION_ENABLED=false \
  -e ORTHANC__DICOM_ALWAYS_ALLOW_STORE=true \
  -e ORTHANC__DICOM_ALWAYS_ALLOW_FIND=true \
  -e ORTHANC__DICOM_ALWAYS_ALLOW_GET=true \
  -e ORTHANC__DICOM_ALWAYS_ALLOW_MOVE=true \
  -e "ORTHANC__DICOM_MODALITIES={\"TOMO\":[\"TOMO\",\"127.0.0.1\",$DIMSE_PORT]}" \
  -e ORTHANC__DICOM_WEB__ENABLE=true \
  -e ORTHANC__DICOM_WEB__ROOT=/dicom-web/ \
  "$ORTHANC_IMAGE" >/dev/null
wait_http "http://127.0.0.1:$ORTHANC_HTTP_PORT/system" "Orthanc HTTP"
wait_tcp "127.0.0.1" "$ORTHANC_DIMSE_PORT" "Orthanc DIMSE"

# Register Orthanc peers (DIMSE and STOW-RS) in Tomo.
curl -sf -X POST -H "Content-Type: application/json" \
  -d "{\"ae_title\":\"ORTHANC\",\"endpoint\":\"127.0.0.1:$ORTHANC_DIMSE_PORT\"}" \
  "http://127.0.0.1:$HTTP_PORT/api/gateway/peers" >/dev/null
curl -sf -X POST -H "Content-Type: application/json" \
  -d "{\"ae_title\":\"ORTHANC_WEB\",\"endpoint\":\"stow://127.0.0.1:$ORTHANC_HTTP_PORT/dicom-web/studies\"}" \
  "http://127.0.0.1:$HTTP_PORT/api/gateway/peers" >/dev/null

echo "--- 6a. Tomo peer probes (DIMSE + STOW-RS) against Orthanc ---"
curl -sf -X POST "http://127.0.0.1:$HTTP_PORT/api/gateway/peers/ORTHANC/test" | jq -e '.ok == true and .dimse_status == 0' >/dev/null
STOW_PROBE="$(curl -sf -X POST "http://127.0.0.1:$HTTP_PORT/api/gateway/peers/ORTHANC_WEB/test")"
echo "$STOW_PROBE"
echo "$STOW_PROBE" | jq -e '.ok == true and (.http_status >= 200 and .http_status < 500)' >/dev/null
echo "PASS: peer probes (DIMSE + STOW-RS)"

echo "--- 6b. Tomo -> Orthanc via DIMSE C-STORE (POST /api/gateway/outbound) ---"
curl -sf -X POST -H "Content-Type: application/json" \
  -d "{\"study_uid\":\"$MR_STUDY_UID\",\"destination_ae\":\"ORTHANC\"}" \
  "http://127.0.0.1:$HTTP_PORT/api/gateway/outbound" >/dev/null

FOUND_MR=""
for _ in $(seq 1 30); do
  FOUND_MR="$(curl -sf "http://127.0.0.1:$ORTHANC_HTTP_PORT/studies?expand" | jq -r ".[] | select(.MainDicomTags.StudyInstanceUID == \"$MR_STUDY_UID\") | .ID" || true)"
  if [ -n "$FOUND_MR" ]; then
    break
  fi
  sleep 1
done
test -n "$FOUND_MR"
echo "PASS: Tomo -> Orthanc DIMSE C-STORE"

echo "--- 6c. Tomo -> Orthanc via DICOMweb STOW-RS ---"
curl -sf -X POST -H "Content-Type: application/json" \
  -d "{\"study_uid\":\"$CT_STUDY_UID\",\"series_uid\":\"$CT_SERIES_UID\",\"destination_ae\":\"ORTHANC_WEB\"}" \
  "http://127.0.0.1:$HTTP_PORT/api/gateway/outbound" >/dev/null

FOUND_CT=""
for _ in $(seq 1 30); do
  FOUND_CT="$(curl -sf "http://127.0.0.1:$ORTHANC_HTTP_PORT/studies?expand" | jq -r ".[] | select(.MainDicomTags.StudyInstanceUID == \"$CT_STUDY_UID\") | .ID" || true)"
  if [ -n "$FOUND_CT" ]; then
    break
  fi
  sleep 1
done
test -n "$FOUND_CT"
echo "PASS: Tomo -> Orthanc STOW-RS"

echo "--- 6d. Orthanc -> Tomo via DIMSE C-STORE ---"
cp "$WORKDIR/iod/ct.dcm" "$WORKDIR/orthanc/inbound.dcm"
dcmodify -nb \
  -m "(0020,000D)=2.25.7200001" \
  -m "(0020,000E)=2.25.7200001.1" \
  -m "(0008,0018)=2.25.7200001.1.1" \
  -m "(0010,0020)=ORTHANC-PUSH-PAT" \
  "$WORKDIR/orthanc/inbound.dcm"
INBOUND_OID="$(curl -sf -X POST --data-binary @"$WORKDIR/orthanc/inbound.dcm" "http://127.0.0.1:$ORTHANC_HTTP_PORT/instances" | jq -r '.ID')"
test -n "$INBOUND_OID" && test "$INBOUND_OID" != "null"
curl -sf -X POST -d "$INBOUND_OID" "http://127.0.0.1:$ORTHANC_HTTP_PORT/modalities/TOMO/store" >/dev/null

FOUND_INBOUND=""
for _ in $(seq 1 20); do
  curl -sf -X POST "http://127.0.0.1:$HTTP_PORT/api/gateway/spool/flush" >/dev/null || true
  CNT="$(curl -sf "http://127.0.0.1:$HTTP_PORT/dicomweb/studies?StudyInstanceUID=2.25.7200001" | jq 'length')"
  if [ "$CNT" = "1" ]; then
    FOUND_INBOUND="yes"
    break
  fi
  sleep 1
done
test "$FOUND_INBOUND" = "yes"
echo "PASS: Orthanc -> Tomo DIMSE C-STORE"

echo "--- 6e. Cross-vendor C-MOVE Prior Prefetch (POST /api/studies/{study}/prefetch) ---"
CT_PATIENT_ID="$(curl -sf "http://127.0.0.1:$HTTP_PORT/dicomweb/studies?StudyInstanceUID=$CT_STUDY_UID" | jq -r '.[0]["00100020"]["Value"][0]')"
test -n "$CT_PATIENT_ID" && test "$CT_PATIENT_ID" != "null"
cp "$WORKDIR/iod/ct.dcm" "$WORKDIR/orthanc/prior.dcm"
PRIOR_STUDY_UID="2.25.7300001"
dcmodify -nb \
  -m "(0020,000D)=$PRIOR_STUDY_UID" \
  -m "(0020,000E)=$PRIOR_STUDY_UID.1" \
  -m "(0008,0018)=$PRIOR_STUDY_UID.1.1" \
  -m "(0010,0020)=$CT_PATIENT_ID" \
  -m "(0008,0020)=20240115" \
  -m "(0008,1030)=Prior Chest CT" \
  "$WORKDIR/orthanc/prior.dcm"
curl -sf -X POST --data-binary @"$WORKDIR/orthanc/prior.dcm" "http://127.0.0.1:$ORTHANC_HTTP_PORT/instances" >/dev/null

PREFETCH_RESP="$(curl -sf -X POST -H "Content-Type: application/json" \
  -d '{"source_ae":"ORTHANC","move_destination_ae":"TOMO","lookback_days":3650}' \
  "http://127.0.0.1:$HTTP_PORT/api/studies/$CT_STUDY_UID/prefetch")"
echo "$PREFETCH_RESP"
echo "$PREFETCH_RESP" | jq -e '.candidates_found >= 1 and (.moved_priors | length) >= 1 and .total_completed_subops >= 1 and .total_failed_subops == 0' >/dev/null

curl -sf -X POST "http://127.0.0.1:$HTTP_PORT/api/gateway/spool/flush" >/dev/null || true
PRIOR_CNT="0"
for _ in $(seq 1 15); do
  PRIOR_CNT="$(curl -sf "http://127.0.0.1:$HTTP_PORT/dicomweb/studies?StudyInstanceUID=$PRIOR_STUDY_UID" | jq 'length')"
  if [ "$PRIOR_CNT" = "1" ]; then
    break
  fi
  sleep 1
done
if [ "$PRIOR_CNT" != "1" ]; then
  echo "ERROR: expected prefetched prior study $PRIOR_STUDY_UID in Tomo, got count=$PRIOR_CNT" >&2
  exit 1
fi
echo "PASS: Cross-vendor C-MOVE Prior Prefetch"

echo "================================================================"
echo "ALL 6 CONFORMANCE PILLARS PASSED"
echo "================================================================"
