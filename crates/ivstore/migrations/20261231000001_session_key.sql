-- What the session ids given to MCP clients are signed with. It's kept, so an
-- id outlives the process that gave it, as its session does.
create table session_key (
  singleton boolean primary key default true check (singleton),
  key bytea not null check (octet_length(key) = 32)
);
