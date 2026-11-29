-- 0010_downloads.sql — download counters.
--
-- The tarball proxy route (GET /tarballs/{file}) is the single counting
-- point: every successfully served download bumps BOTH rows in one
-- transaction — pack_versions.downloads (per-version history, shown on the
-- detail page) and packs.downloads (per-pack total, the display field on
-- list cards and the machine index). Counting is best-effort: a counter
-- failure never fails the download itself.
--
-- Deploy note (docs/designs/pack-market-contract.md): migrations run before
-- the new image rolls; deploy.sh/deploy-dev.sh apply this file to both the
-- public (prod) and market_dev schemas automatically.

alter table packs add column if not exists downloads bigint not null default 0;
alter table pack_versions add column if not exists downloads bigint not null default 0;
