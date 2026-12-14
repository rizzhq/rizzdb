create table t (id int primary key, a int, b text, c float8, d numeric(10,2));
insert into t values (1,10,'x',1.5,2.25),(2,20,'y',null,3.10),(3,null,'X',-0.0,null),(4,10,null,2.5,1.00);
create table u (id int primary key, tid int, v int);
insert into u values (1,1,100),(2,1,200),(3,2,300),(4,null,400);
select t.id from t join u on u.tid = t.id and u.v > (select min(v) from u u3 where u3.tid = t.id) order by 1;
select t.id from t join u on u.tid = t.id where u.v > (select min(v) from u u3 where u3.tid = t.id) order by 1;
