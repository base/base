# `base-prover-nitro-host`

TEE prover host worker for AWS Nitro Enclaves.

## Subcommands

- **`server`** — Claims Nitro TEE jobs from `PROVER_SERVICE_ENDPOINT` and forwards them to the enclave over vsock. On Linux, it also exposes the registrar-facing signer JSON-RPC API.
- **`local`** *(feature-gated)* — Claims Nitro TEE jobs using in-process local enclave instances for local development.

## Worker Mode

Worker mode is the only supported runtime mode:

```bash
cargo build --package base-prover-nitro-host
```

It requires `PROVER_SERVICE_ENDPOINT` and claims AWS Nitro TEE jobs through the
prover-service worker API.

For local worker development, enable the `local` feature and use `local`:

```bash
cargo run --package base-prover-nitro-host --features local -- local \
  --prover-service-endpoint "$PROVER_SERVICE_ENDPOINT" \
  --l1-eth-url "$L1_ETH_URL" \
  --l2-eth-url "$L2_ETH_URL" \
  --l2-node-url "$L2_NODE_URL" \
  --l1-beacon-url "$L1_BEACON_URL" \
  --l2-chain-id "$L2_CHAIN_ID"
```

The `just tee nitro-local-worker` recipe wraps the same command.

## Diagnosing Enclave link failures

Pass `--log-enclave-transport` (or set `LOG_ENCLAVE_TRANSPORT=true`; `1`/`yes`/`on`
and `0`/`false`/`no`/`off`/empty are also accepted) to `server` to enable the
host's existing debug logs for Enclave link frames without changing other log
levels. Explicit `base_proof_tee_nitro_enclave::transport=...` directives in
`RUST_LOG` and broader `trace` settings (`RUST_LOG=trace`,
`base_proof_tee_nitro_enclave=trace`, or `-vvvvv`) take precedence. You can also
enable the same logs directly via `RUST_LOG` with a base level, for example
`RUST_LOG=info,base_proof_tee_nitro_enclave::transport=debug` (setting only the
transport directive without a base level silences all other targets).

For a prove request, look for frame events inside the nested `proof_request`
span after `sending prove request to enclave` (when
`TEE_PROVER_REGISTRY_ADDRESS` is set, the outer `nitro.prove` span first
exchanges `SignerPublicKey` frames to select a valid enclave, and claim
readiness polls emit the same handshake frames outside `nitro.prove`).
`sending prove request to enclave` is logged before vsock connect, validation,
and serialization, so the gap before `frame write start` covers all three.
`frame write complete` marks a successful host-side flush; it confirms only the
host-side send, not that the enclave decoded the request or began proving.
`frame read complete` means a response frame was decoded and can carry an
Enclave rejection rather than a proof.

## Health checks

The registrar-facing RPC server exposes:

- `GET /readyz` returns 200 once the host HTTP server is accepting requests. It
  does not require an onchain-registered signer, so the registrar probes it to
  bootstrap new instances without depending on registration-gated health.
- When `TEE_PROVER_REGISTRY_ADDRESS` is configured, `GET /healthz` becomes healthy
  once any enclave signer is valid onchain or its registered image hash matches
  `--tee-pending-image-hash` / `TEE_PENDING_IMAGE_HASH`. Health then stays healthy,
  even after deregistration or an L1 RPC failure. Without a pending hash, only a
  currently valid signer can set this latch. Proving and enclave routing always
  require current onchain validity, regardless of the health latch.

To deploy the next enclave image before its onchain activation, set
`TEE_PENDING_IMAGE_HASH` to `keccak256(PCR0_raw_bytes)` for that image, the same
value as the next `AggregateVerifier.TEE_IMAGE_HASH`. The hash must be nonzero
and requires `TEE_PROVER_REGISTRY_ADDRESS`. Deploy and register the new provers,
then execute the onchain task that switches the expected image hash. The pending
hash flag can then be removed. A signer registered with any other image hash
cannot make an unlatched health check succeed unless it is valid onchain.

New-image provers pass `/healthz` but cannot prove until the onchain task
executes, and old-image provers stop proving once it does. Run the new provers
alongside the old ones in a separate ASG attached to the target group the
registrar watches, and retire the old provers only after the task lands. Do not
use a separate target group: the registrar only registers instances in its
configured target group and deregisters every other onchain signer as an orphan.
A rolling instance refresh of the existing fleet would replace the old provers
early and stop proving until the task executes.

## Security Model

This unauthenticated RPC listener is an internal control-plane endpoint. Restrict
it to trusted components with private-network controls; never expose it publicly.
The wildcard bind supports EC2 and container networking. Production exposes only
health and signer operations; proof jobs are pulled from prover-service.

## Inspecting the enclave

**Remotely (from your local machine):**

```bash
# Get the enclave signer's Ethereum address
just tee signer-address https://<PROVER_RPC_URL>

# Get PCR0 and teeImageHash (requires: pip3 install cbor2)
just tee remote-pcr0 https://<PROVER_RPC_URL>
```

<details>
<summary>Manual steps (what the recipes do under the hood)</summary>

```bash
# Get the enclave's signer public key
cast rpc enclave_signerPublicKey -r https://<PROVER_RPC_URL>

# Derive the Ethereum address from the public key
PUB_KEY_HEX=$(python3 -c 'data=[<PASTE_BYTE_ARRAY>]; print("0x" + bytes(data[1:]).hex())')
HASH=$(cast keccak $PUB_KEY_HEX)
cast to-check-sum-address "0x${HASH: -40}"

# Get the PCR0 from the attestation document
pip3 install cbor2
cast rpc enclave_signerAttestation -r https://<PROVER_RPC_URL>
# Then parse the CBOR attestation:
python3 -c "import cbor2; data=bytes([<PASTE_BYTE_ARRAY>]); _, _, payload, _ = cbor2.loads(data); doc = cbor2.loads(payload); print('PCR0:', doc['pcrs'][0].hex())"

# Compute the teeImageHash (keccak of raw PCR0 bytes)
cast keccak 0x<PCR0_HEX>
```

</details>

**Via SSH (on the EC2 host):**

```bash
# The instance IP can be found in Datadog by clicking any Prover log entry
# and checking the `data.hostname` field.
ssh root@<INSTANCE_IP>

# List running containers to find the prover
docker ps --format "{{.ID}} {{.Image}} {{.Command}}"

# Get enclave measurements including PCR0
docker exec <PROVER_CONTAINER_ID> /app/nitro-cli describe-enclaves
```

The `PCR0` in the output is the enclave image measurement. It only changes when
the enclave image (EIF) is rebuilt. The `teeImageHash` used onchain is
`keccak256(PCR0_raw_bytes)`.
