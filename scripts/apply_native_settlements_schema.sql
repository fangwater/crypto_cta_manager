-- Explicit maintenance in the CN Manager database.
BEGIN;
CREATE TABLE cn_futures_settlements (
    source_id text NOT NULL REFERENCES cta_order_sources(source_id),
    trading_day text NOT NULL CHECK (trading_day ~ '^[0-9]{8}$'),
    queried_us bigint NOT NULL CHECK (queried_us > 0),
    sha256 text NOT NULL CHECK (sha256 ~ '^[a-f0-9]{64}$'),
    receipt jsonb NOT NULL,
    PRIMARY KEY (source_id,trading_day,sha256),
    UNIQUE (source_id,trading_day,queried_us),
    CHECK (receipt->>'source_id' = source_id AND receipt->>'trading_day' = trading_day AND receipt->>'sha256' = sha256)
);
COMMIT;
