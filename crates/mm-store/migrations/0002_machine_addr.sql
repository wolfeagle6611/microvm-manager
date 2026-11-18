-- 起机成功后记录 Machine 在节点内网上的地址，供代理转发使用。
alter table machines add column if not exists addr text;
