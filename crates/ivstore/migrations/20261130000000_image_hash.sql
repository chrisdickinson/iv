-- The image a Root Frame's patch was linked from, as `sha256:<hex>`, so a run
-- traces to the exact harness that produced it. Null for action records and
-- for patches built in code. Records are deleted once removed; the `created`
-- event's detail keeps the image.
alter table activation_records add column image text;
