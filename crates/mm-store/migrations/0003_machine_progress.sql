-- sweeper 需要知道每台 Machine 有多久没被推进。
alter table machines add column if not exists updated_at_ms bigint not null default 0;

create index if not exists machines_stalled
    on machines (updated_at_ms)
    where state not in ('stopped', 'failed');
