-- 阶段一：单 Node 闭环所需的最小 schema。
-- 权威状态只有这一个库。Redis 不在这里。

create table if not exists workspaces (
    id              text primary key,
    tenant_id       text        not null,
    spec_vcpu       smallint    not null check (spec_vcpu between 1 and 32),
    spec_mem_mib    integer     not null check (spec_mem_mib between 1 and 262144),
    sandbox_class   text        not null check (sandbox_class in ('firecracker', 'kata')),
    state_epoch     bigint      not null check (state_epoch >= 1),
    created_at      timestamptz not null default now()
);

create table if not exists machines (
    id                  text primary key,
    workspace_id        text     not null references workspaces (id),
    node_id             text     not null,
    worker_id           text     not null,
    epoch               bigint   not null check (epoch >= 1),
    state               text     not null check (
                            state in ('pending', 'starting', 'mounted', 'ready', 'draining', 'stopped', 'failed')
                        ),
    version             bigint   not null check (version >= 1),
    lease_expires_at_ms bigint   not null,
    created_at          timestamptz not null default now()
);

-- 一个 Workspace 同时只能有一台活着的 Machine。让非法状态在数据库里不可表示。
create unique index if not exists machines_one_active_per_workspace
    on machines (workspace_id)
    where state not in ('stopped', 'failed');
