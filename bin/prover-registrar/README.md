# base-proof-tee-registrar

Automated TEE prover signer registration service.

Discovers TEE prover instances via an AWS ALB target group, validates their Nitro
attestations, generates P-384 inverse hints, and submits certificate-cache and
signer-registration transactions onchain.

## Discovery Cache TTL

When an instance disappears from otherwise successful AWS/ALB discovery output
or is reported unhealthy, the registrar preserves its last-known active signers
for `--instance-cache-ttl-cycles` cycles
(`BASE_REGISTRAR_INSTANCE_CACHE_TTL_CYCLES`, default `5`). Shorter TTLs can
speed up cleanup for genuinely removed instances but increase exposure to
transient AWS/ALB flakes; longer TTLs protect against flakes but delay real
cleanup.

## CRL Checks

Fail-closed AWS Nitro CRL checks are enabled by default via `--crl-checks-enabled`
(`BASE_REGISTRAR_CRL_CHECKS_ENABLED`, default `true`) and require outbound HTTPS access to
`aws-nitro-enclaves-crl.s3.*.amazonaws.com`. Pass `--crl-checks-enabled=false` in air-gapped or
devnet environments without egress. The older `--crl-nitro-verifier-address` flag is deprecated
and ignored.
