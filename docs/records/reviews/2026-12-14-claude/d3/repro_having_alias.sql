create table t (id int primary key, a int, b text, c float8, d numeric(10,2));
insert into t values (1,10,'x',1.5,2.25),(2,20,'y',null,3.10),(3,null,'X',-0.0,null),(4,10,null,2.5,1.00);
select a, a*100 as b from t group by a having count(b) = 1 order by 1 nulls last;
select a, 'zz' as b from t group by a having min(b) = 'x' order by 1;
select a, -a as id from t group by a having sum(id) > 3 order by 1;
select a, sum(id) as id from t group by a having max(id) > 2 order by 1;
