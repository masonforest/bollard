-- Epochs end with a handoff, and winning entries anchor the log instead of gating the draw.
alter table entries rename column tip to anchor;
alter table entries drop column valid;
alter table epochs rename column checkpoint_tip to anchor;
alter table epochs alter column anchor drop not null;   -- null when the block had no entries
-- The Bitcoin block an EpochStart or Handoff names. If that block leaves the chain, so does the entry.
alter table log add column block_height integer;
alter table log add column block_hash text;
create index log_blocks on log(block_height) where block_height is not null;
-- Proof that a leader signed two different entries in the same place. Evidence only.
create table equivocations (
  prev   bytea not null,
  leader bytea not null,
  height integer not null,
  a      bytea not null,
  b      bytea not null,
  seen   bigint not null,
  primary key (prev, leader, height)
);
