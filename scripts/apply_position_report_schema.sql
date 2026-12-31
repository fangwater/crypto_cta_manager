-- Explicit maintenance for existing Manager databases. No startup DDL.
BEGIN;
-- Opt-in daily position report at 08:00 Shanghai time. An account without a row
-- has it switched off.
CREATE TABLE cta_position_report_settings (
    source_id text PRIMARY KEY REFERENCES cta_order_sources(source_id),
    enabled boolean NOT NULL,
    next_report_ms bigint NOT NULL CHECK (next_report_ms % 86400000 = 0),
    last_report_ms bigint,
    last_position_count integer,
    last_error text,
    updated_by bigint REFERENCES cta_users(user_id),
    updated_at timestamp with time zone NOT NULL DEFAULT now()
);
-- report_time is Shanghai wall-clock time.
CREATE TABLE cta_position_reports (
    source_id text NOT NULL REFERENCES cta_order_sources(source_id),
    account text NOT NULL,
    report_time timestamp without time zone NOT NULL CHECK (report_time::time = '08:00'),
    symbol text NOT NULL,
    quantity double precision NOT NULL CHECK (quantity > '-Infinity'::double precision AND quantity < 'Infinity'::double precision),
    price double precision NOT NULL CHECK (price > 0 AND price < 'Infinity'::double precision),
    PRIMARY KEY (source_id, report_time, symbol)
);
COMMIT;
