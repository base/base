CREATE SEQUENCE IF NOT EXISTS proof_requests_generation_seq START WITH 1;

ALTER TABLE proof_requests
    ADD COLUMN IF NOT EXISTS generation BIGINT NOT NULL DEFAULT 0;

ALTER TABLE proof_requests
    ALTER COLUMN generation SET DEFAULT nextval('proof_requests_generation_seq');

ALTER SEQUENCE proof_requests_generation_seq
    OWNED BY proof_requests.generation;
