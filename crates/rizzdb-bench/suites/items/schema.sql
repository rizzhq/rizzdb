CREATE TABLE items (
    id INT PRIMARY KEY,
    cat INT NOT NULL,
    price INT NOT NULL,
    qty INT NOT NULL,
    title TEXT NOT NULL,
    attrs JSON
);
