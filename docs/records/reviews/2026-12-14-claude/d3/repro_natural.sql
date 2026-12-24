create table a1 (id int primary key, k int, va text);
create table c3 (q int primary key, k int);
insert into a1 values (1,1,'a1'),(2,2,'a2'),(3,null,'a3');
insert into c3 values (7,1),(8,2);
select * from a1 natural join c3 order by id;
select * from a1 natural join (select 1 as k, 2 as k) d;
select * from a1, a1;
