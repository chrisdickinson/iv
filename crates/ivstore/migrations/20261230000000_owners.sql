-- Who each session belongs to. Until now there was one person: whoever ran the
-- harness, `local`.
alter table sessions add column owner text not null default 'local';
alter table sessions alter column owner drop default;

create index sessions_owner_idx on sessions (owner, created_at desc);

-- Who a Root Frame's call is for, and who made it. Null for action records.
alter table activation_records add column owner text;
alter table activation_records add column actor text;
