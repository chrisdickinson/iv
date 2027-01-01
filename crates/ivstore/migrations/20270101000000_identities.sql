-- Who may log in to a hosted server, and whose sessions and instances are
-- theirs. An owner is iv's own id, so someone keeps what they have when the
-- provider they log in with changes. One may have several logins.
create table identities (
  -- Who says they're `subject`, as in the tokens it issues.
  issuer text not null,
  subject text not null,
  owner text not null,
  created_at timestamptz not null default now(),
  primary key (issuer, subject)
);
