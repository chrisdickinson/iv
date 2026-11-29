-- Replace text columns holding enum-like values with Postgres enum types.
create type conversation_status as enum ('in_progress', 'inactive', 'concluded');

alter table conversations drop constraint if exists conversations_status_check;
alter table conversations alter column status type conversation_status using status::conversation_status;

create type record_state as enum ('running', 'parked', 'suspended');

alter table activation_records alter column state type record_state using state::record_state;
