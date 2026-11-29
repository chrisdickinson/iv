-- Sessions correlate the calls one external conversation (e.g. a TUI chat)
-- makes into the harness.
create table sessions (
  id uuid primary key,
  agent text not null,
  title text not null,
  created_at timestamptz not null default now()
);

create table conversations (
  id uuid primary key,
  session_id uuid references sessions (id) on delete cascade,
  agent text not null,
  -- The facilitator record that started the conversation.
  record_id uuid not null,
  provider text not null,
  model text not null,
  status text not null check (status in ('in_progress', 'inactive', 'concluded')),
  created_at timestamptz not null default now(),
  updated_at timestamptz not null default now()
);

create index conversations_session_idx on conversations (session_id, agent, created_at);

create table messages (
  conversation_id uuid not null references conversations (id) on delete cascade,
  seq integer not null,
  role text not null,
  -- A provider-neutral `ivllm::Message`.
  body jsonb not null,
  created_at timestamptz not null default now(),
  primary key (conversation_id, seq)
);

-- The live Activation Tree. Rows are deleted as records leave the tree.
create table activation_records (
  id uuid primary key,
  parent_id uuid,
  patch text not null,
  node text,
  hook text,
  session_id uuid,
  caller text,
  input jsonb not null,
  causes uuid[] not null,
  via text,
  state text not null,
  created_at timestamptz not null default now()
);

create index activation_records_parent_idx on activation_records (parent_id);

-- Every tree transition, in order. Records reference the ids of records that
-- have since been replaced; this log is where those ids remain traceable.
create table activation_events (
  seq bigserial primary key,
  record_id uuid not null,
  kind text not null,
  detail jsonb,
  at timestamptz not null default now()
);

create index activation_events_record_idx on activation_events (record_id);
