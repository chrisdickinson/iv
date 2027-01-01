-- Whether an instance was made for a single call, by a client that will ask how
-- it went. It closes a while after the call ends, rather than at its limit.
alter table instances add column single boolean not null default false;
