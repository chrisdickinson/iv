-- Every instance of an image's exports that a client made, whichever server
-- runs it. These take over from the `detached_*` tables, which are left for
-- servers of earlier builds.

-- The servers that are running.
create table servers (
  id uuid primary key,
  -- Servers of one pool take over each other's instances.
  pool text not null,
  -- Where it listens. A server that finds another here knows it's gone.
  address text not null,
  -- The image it runs, which can go on with that image's calls.
  image text not null,
  beat_at timestamptz not null default now()
);

create index servers_pool_idx on servers (pool);

create table instances (
  -- What clients call it.
  name text primary key,
  pool text not null,
  image text not null,
  -- The server running it. With none, one of the pool will claim it.
  server uuid references servers (id) on delete set null,
  owner text not null,
  created_at timestamptz not null,
  -- Its time limit. One without any lasts as long as the connection `holder`,
  -- to the server `holder_server`.
  expires_at timestamptz,
  holder uuid,
  holder_server uuid,
  -- When to close it: at its limit, or a while after its connection dropped.
  close_at timestamptz,
  -- An `ivagent::server::protocol::Closed`, once it's to close.
  closing text
);

create index instances_server_idx on instances (server);
create index instances_pool_idx on instances (pool) where server is null;
create index instances_owner_idx on instances (owner, created_at);
create index instances_holder_idx on instances (holder) where holder is not null;
create index instances_holder_server_idx on instances (holder_server)
  where holder_server is not null;

-- The calls clients asked for.
create table instance_calls (
  -- The call's Root Frame. Its records are in `activation_records` while it
  -- runs.
  root uuid primary key,
  instance text not null references instances (name) on delete cascade,
  side text not null,
  profile text not null,
  hook text not null,
  input jsonb not null,
  session_id uuid,
  caller text,
  actor text not null,
  -- Whether its Root Frame was ever stored. If not, it's still to start.
  started boolean not null default false,
  cancelled boolean not null default false,
  -- An `ivcore::CallOutcome`, once it ends.
  outcome jsonb
);

create index instance_calls_instance_idx on instance_calls (instance, root);
create index instance_calls_session_idx on instance_calls (session_id) where outcome is null;

-- What clients said to running calls that their agents haven't heard.
create table instance_messages (
  id bigint generated always as identity primary key,
  root uuid not null references instance_calls (root) on delete cascade,
  body text not null
);

create index instance_messages_root_idx on instance_messages (root);

-- Instances made for those calls that hold something of their own, e.g. a VM,
-- which ends with the server.
create table instance_made (
  id uuid primary key,
  instance text not null references instances (name) on delete cascade,
  name text not null
);

create index instance_made_instance_idx on instance_made (instance);

-- The conversations that ran in them.
create table instance_conversations (
  conversation_id uuid primary key,
  instance text not null references instances (name) on delete cascade
);

create index instance_conversations_instance_idx on instance_conversations (instance);

-- The servers whose clients follow an instance another server runs.
create table instance_followers (
  instance text not null references instances (name) on delete cascade,
  server uuid not null references servers (id) on delete cascade,
  -- When it last had a new client to tell of everything.
  since timestamptz not null default now(),
  asked_at timestamptz not null default now(),
  primary key (instance, server)
);

create index instance_followers_server_idx on instance_followers (server);

-- What's told to those clients. It outlasts the instance, so they hear the end
-- of it, but not for long.
create table instance_notices (
  id bigint generated always as identity primary key,
  instance text not null,
  body jsonb not null,
  created_at timestamptz not null default now()
);

create index instance_notices_instance_idx on instance_notices (instance, id);
create index instance_notices_created_at_idx on instance_notices (created_at);

-- The server that made each record, to clean up after it.
alter table activation_records add column server uuid;

create index activation_records_server_idx on activation_records (server)
  where server is not null;
