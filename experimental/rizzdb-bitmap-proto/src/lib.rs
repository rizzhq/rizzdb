//! Prototype of a bitmap index made of immutable pieces, against the engine's resident index.
//!
//! A piece holds, per index position, a bitmap of row ids per value code, and the set of rows it
//! wrote (`touched`). A row rewritten by a newer piece is masked out of every older one, so the
//! pieces together answer exactly, with no table of each row's latest value. The two candidate
//! designs of the target architecture read the same way and differ in what a piece is:
//!
//! - **segments**: a piece is a flushed index delta, merged by the index's own policy, so a
//!   table has a few of them whatever its size;
//! - **in data runs**: a piece is the index section of one run file of the table's row tree, so
//!   there are as many pieces as run files and a piece is rebuilt whenever its run is compacted.
//!
//! [`Signed`] is a third reading of the same pieces, possible for segments only: every piece
//! after the first names the rows that lost each value, so the first is read unmasked.
//!
//! [`MemStore`] keeps the pieces in memory; [`FileStore`] reads them from one file per piece
//! through a cache of decoded bitmaps. Not production code: integer codes only, no deletes, no
//! snapshot visibility.

pub mod eval;
pub mod piece;
pub mod signed;
pub mod store;

pub use eval::{FacetAnswer, FacetQuery, Index, candidates, facets};
pub use piece::{Bm, Piece, build_pieces, merge, piece_of_rows};
pub use signed::Signed;
pub use store::{FileStore, MemStore, Store};
