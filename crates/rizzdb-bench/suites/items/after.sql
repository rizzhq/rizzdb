CREATE INDEX idx_items_cat_price ON items (cat, price);
CREATE FULLTEXT INDEX idx_items_fts ON items (title);
CREATE INDEX idx_items_attrs ON items USING BITMAP (attrs);
