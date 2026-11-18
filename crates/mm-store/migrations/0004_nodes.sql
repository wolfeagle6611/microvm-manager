-- 节点注册与心跳。§4.3：15 秒无心跳判 suspect，宽限 10 秒后判 dead 并递增受影响 Workspace 的 Epoch。
create table if not exists nodes (
    id             text primary key,
    addr           text        not null,
    cpu_total      integer     not null check (cpu_total >= 0),
    mem_mib_total  integer     not null check (mem_mib_total >= 0),
    state          text        not null check (state in ('active', 'suspect', 'dead', 'draining')),
    heartbeat_at_ms bigint     not null,
    registered_at  timestamptz not null default now()
);

create index if not exists nodes_by_heartbeat on nodes (heartbeat_at_ms)
    where state in ('active', 'suspect');
