create table j1 (id int primary key, g int);
create table j2 (id int primary key, h int);
insert into j1 values (1,1),(2,1),(3,2);
insert into j2 values (1,5),(2,6);
select count(*) from j1 join j2 on j1.id = j2.id;
select j1.g, sum(j2.h) from j1 join j2 on j1.id = j2.id group by j1.g order by 1;
select count(*) from j1 cross join j2;
select count(*) from (select j1.g from j1 join j2 on j1.id = j2.id) d;
