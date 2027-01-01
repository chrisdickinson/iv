-- The Postgres tables of the same names, in ../migrations, without what servers
-- share. Ids, times and JSON are text, so `sqlite3` shows them as they are.

create table sessions (
  id text primary key,
  owner text not null,
  agent text not null,
  title text not null,
  created_at text not null
) strict;

create index sessions_owner_idx on sessions (owner, created_at);

create table conversations (
  id text primary key,
  session_id text references sessions (id) on delete cascade,
  agent text not null,
  -- The facilitator record that holds the conversation.
  record_id text not null,
  provider text not null,
  model text not null,
  status text not null check (status in ('in_progress', 'inactive', 'concluded')),
  created_at text not null,
  updated_at text not null
) strict;

create index conversations_session_idx on conversations (session_id, agent, created_at);
create index conversations_record_idx on conversations (record_id);

create table messages (
  conversation_id text not null references conversations (id) on delete cascade,
  seq integer not null,
  role text not null,
  -- A provider-neutral `ivllm::Message`.
  body text not null,
  created_at text not null,
  primary key (conversation_id, seq)
) strict;

-- The live Activation Tree. Rows are deleted as records leave the tree.
create table activation_records (
  id text primary key,
  parent_id text,
  patch text not null,
  node text,
  hook text,
  image text,
  session_id text,
  caller text,
  owner text,
  actor text,
  input text not null,
  -- An array of ids.
  causes text not null,
  via text,
  state text not null,
  created_at text not null
) strict;

-- Every tree transition, in order. A Root Frame's first has its call's input,
-- and its last the outcome.
create table activation_events (
  seq integer primary key autoincrement,
  record_id text not null,
  kind text not null,
  detail text,
  at text not null
) strict;

create index activation_events_record_idx on activation_events (record_id);

-- What the session ids given to MCP clients are signed with.
create table session_key (
  singleton integer primary key check (singleton = 1),
  key blob not null check (length(key) = 32)
) strict;
