-- Detached instances, which the server at an address leaves for the next one
-- there to resume.
create table detached_instances (
  -- What clients call it.
  name text primary key,
  address text not null,
  owner text not null,
  created_at timestamptz not null,
  expires_at timestamptz not null
);

create index detached_instances_address_idx on detached_instances (address, created_at);

-- The calls clients made into them.
create table detached_calls (
  -- The call's Root Frame. Its records are in `activation_records` while it
  -- runs.
  root uuid primary key,
  instance text not null references detached_instances (name) on delete cascade,
  side text not null,
  profile text not null,
  session_id uuid,
  -- An `ivcore::CallOutcome`, once it ends.
  outcome jsonb
);

create index detached_calls_instance_idx on detached_calls (instance);

-- Instances made for those calls that hold something of their own, e.g. a VM,
-- which ends with the server.
create table detached_made (
  id uuid primary key,
  instance text not null references detached_instances (name) on delete cascade,
  name text not null
);

create index detached_made_instance_idx on detached_made (instance);
