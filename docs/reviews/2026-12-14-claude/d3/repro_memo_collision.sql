create table t (id int primary key, a int, b text, c float8, d numeric(10,2));
insert into t values (1,10,'x',1.5,2.25),(2,20,'y',null,3.10),(3,null,'X',-0.0,null),(4,10,null,2.5,1.00);
create table u (id int primary key, tid int, v int);
insert into u values (1,1,100),(2,1,200),(3,2,300),(4,null,400);
select id, (select sum(v) from u where u.tid = t.id) + 0, (select count(*) from u where u.tid = t.id) + 0 from t order by id;
select id, (select max(v) from u where u.tid = t.id) + 0, (select min(v) from u where u.tid = t.id) + 0 from t order by id;
select id, (select 'A' from u where u.id = t.id) || '', (select 'B' from u where u.id = t.id) || '' from t order by id;
select id, (select sum(v) from u where u.tid = t.id) + 1 from t where (select count(*) from u where u.tid = t.id) > 0 order by id;
