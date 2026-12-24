#!/bin/bash
set -euxo pipefail

: "${VSOCK_CID:?required}"

/lib/systemd/systemd-udevd --daemon

ALLOCATOR_CONFIG=/etc/nitro_enclaves/allocator.yaml
CPU_COUNT=$(grep cpu_count "$ALLOCATOR_CONFIG" | awk '{print $2}')
MEMORY_MIB=$(grep memory_mib "$ALLOCATOR_CONFIG" | awk '{print $2}')

./nitro-cli-config -i
./nitro-enclaves-allocator

ENCLAVE_ID=""
SHUTTING_DOWN=0
SLEEP_PID=""

cleanup() {
    local sig="$1"
    if [ "$SHUTTING_DOWN" -eq 1 ]; then
        return
    fi
    SHUTTING_DOWN=1
    if [ -n "$SLEEP_PID" ]; then
        kill "$SLEEP_PID" 2>/dev/null || true
    fi
    echo "Received ${sig}, terminating enclave ${ENCLAVE_ID:-<none>}"
    if [ -n "$ENCLAVE_ID" ]; then
        ./nitro-cli terminate-enclave --enclave-id "$ENCLAVE_ID" || true
    fi
    exit 0
}

trap 'cleanup SIGTERM' TERM
trap 'cleanup SIGINT' INT

extract_enclave_id() {
    if command -v jq >/dev/null 2>&1; then
        jq -r '.EnclaveID // empty'
    else
        awk -F'"' '/"EnclaveID"[[:space:]]*:/ { print $4; exit }'
    fi
}

enclave_is_running() {
    local desc="$1"
    if command -v jq >/dev/null 2>&1; then
        printf '%s\n' "$desc" | jq -e --arg id "$ENCLAVE_ID" 'any(.[]; .EnclaveID == $id and .State == "RUNNING")' >/dev/null
    else
        printf '%s\n' "$desc" | awk -v id="$ENCLAVE_ID" '
            BEGIN { RS = "}"; found = 0 }
            index($0, "\"EnclaveID\": \"" id "\"") && /"State"[[:space:]]*:[[:space:]]*"RUNNING"/ { found = 1 }
            END { exit(found ? 0 : 1) }
        '
    fi
}

interruptible_sleep() {
    sleep "$1" &
    SLEEP_PID=$!
    wait "$SLEEP_PID" || true
    SLEEP_PID=""
}

RUN_OUTPUT=$(./nitro-cli run-enclave --cpu-count "$CPU_COUNT" --memory "$MEMORY_MIB" --eif-path ./eif.bin --enclave-cid "$VSOCK_CID")
echo "$RUN_OUTPUT"
ENCLAVE_ID=$(printf '%s\n' "$RUN_OUTPUT" | extract_enclave_id)
if [ -z "$ENCLAVE_ID" ]; then
    echo "Failed to extract EnclaveID from nitro-cli run-enclave output" >&2
    exit 1
fi
echo "Enclave ID: $ENCLAVE_ID"

# nitro-cli run-enclave returns immediately; wait for enclave to reach RUNNING
TIMEOUT=120
ELAPSED=0
until enclave_is_running "$(./nitro-cli describe-enclaves)"; do
    interruptible_sleep 2
    ELAPSED=$((ELAPSED + 2))
    if [ "$ELAPSED" -ge "$TIMEOUT" ]; then
        echo "Timed out waiting for enclave $ENCLAVE_ID to reach RUNNING state"
        ./nitro-cli describe-enclaves
        exit 1
    fi
done

echo "Enclave is running"

# Poll until enclave exits
while true; do
    DESC=$(./nitro-cli describe-enclaves)
    if ! enclave_is_running "$DESC"; then
        echo "Enclave $ENCLAVE_ID is no longer running"
        echo "$DESC"
        exit 1
    fi
    interruptible_sleep 30
done
