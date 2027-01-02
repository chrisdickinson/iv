-- What clients lend the instances they make: an instance for an input of the
-- image, whose tools run where the client does.

create table instance_loans (
  instance text not null references instances (name) on delete cascade,
  input text not null,
  -- An `ivagent::Lent`: the tools of each profile.
  lent jsonb not null,
  -- The hash of the secret its client lends it with.
  secret text not null,
  -- The process that lends it, which the last to follow it is.
  lender uuid,
  primary key (instance, input)
);

-- Calls to those tools, until whatever made them has the answer. They hold
-- what's in the files an agent reads.
create table loan_calls (
  id uuid primary key,
  instance text not null,
  input text not null,
  -- An `ivagent::LentCall`.
  call jsonb not null,
  -- The lender that has it, and when it last said so.
  taken_by uuid,
  seen_at timestamptz,
  -- An `ivagent::server::protocol::LoanAnswer`, once there is one.
  answer jsonb,
  foreign key (instance, input) references instance_loans (instance, input) on delete cascade
);

create index loan_calls_loan_idx on loan_calls (instance, input, id);
