//! Accounted `Vec` and byte-buffer wrappers backed by [`AccountingAlloc`] for
//! eviction/backpressure memory classes (`ADR-0113`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use ::alloc::sync::Arc;
use ::alloc::vec::Vec;
use core::fmt;
use core::ops::{Deref, DerefMut};
#[cfg(feature = "std")]
use std::io;

use super::alloc::AccountingAlloc;
use super::{MemoryClass, MemoryManager};

/// A heap vector whose exact backing capacity is automatically accounted into a [`MemoryManager`]
/// class via [`AccountingAlloc`] (`ADR-0113`), for eviction/backpressure classes (`Cache`,
/// `WriteBuffer`, `IndexDelta`) where growth is braked externally rather than failing allocations.
#[derive(Clone)]
pub struct AccountingVec<T> {
    inner: Vec<T, AccountingAlloc>,
}

impl<T> AccountingVec<T> {
    /// Creates an empty vector accounting into `manager` / `class`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: Vec::new_in(AccountingAlloc::new(manager, class)),
        }
    }

    /// Creates a vector pre-allocated for `capacity` elements in `manager` / `class`.
    #[must_use]
    pub fn with_capacity(capacity: usize, manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: Vec::with_capacity_in(capacity, AccountingAlloc::new(manager, class)),
        }
    }

    /// Appends `value`.
    #[inline]
    pub fn push(&mut self, value: T) {
        self.inner.push(value);
    }

    /// Appends all elements from `slice`.
    #[inline]
    pub fn extend_from_slice(&mut self, slice: &[T])
    where
        T: Clone,
    {
        self.inner.extend_from_slice(slice);
    }

    /// Reserves capacity for at least `additional` more elements.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.inner.reserve(additional);
    }

    /// Resizes the vector to `new_len`.
    #[inline]
    pub fn resize(&mut self, new_len: usize, value: T)
    where
        T: Clone,
    {
        self.inner.resize(new_len, value);
    }

    /// Number of elements.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the vector is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Allocated capacity in elements.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Exact heap bytes currently accounted by this vector's backing allocation.
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.inner
            .capacity()
            .saturating_mul(core::mem::size_of::<T>())
    }

    /// Clears elements without releasing capacity (retained capacity stays accounted).
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Shortens the vector to `len`.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.inner.truncate(len);
    }

    /// Shrinks capacity to fit `self.len()`, releasing excess bytes back to the manager.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.inner.shrink_to_fit();
    }

    /// Immutable slice view.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        self.inner.as_slice()
    }

    /// Mutable slice view.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        self.inner.as_mut_slice()
    }
}

impl<T: fmt::Debug> fmt::Debug for AccountingVec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.as_slice().fmt(f)
    }
}

impl<T> Deref for AccountingVec<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T> DerefMut for AccountingVec<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        self.as_mut_slice()
    }
}

impl<T: PartialEq> PartialEq for AccountingVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Eq> Eq for AccountingVec<T> {}

/// Byte buffer backed by [`AccountingAlloc`] for eviction/backpressure classes (`ADR-0113`).
#[derive(Clone)]
pub struct AccountingBuf {
    inner: AccountingVec<u8>,
}

impl AccountingBuf {
    /// Creates an empty byte buffer accounting into `manager` / `class`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: AccountingVec::new(manager, class),
        }
    }

    /// Creates a byte buffer with `capacity` bytes pre-allocated in `manager` / `class`.
    #[must_use]
    pub fn with_capacity(capacity: usize, manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: AccountingVec::with_capacity(capacity, manager, class),
        }
    }

    /// Copies `bytes` into an exact-capacity accounted buffer.
    #[must_use]
    pub fn from_slice(bytes: &[u8], manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        let mut buf = Self::with_capacity(bytes.len(), manager, class);
        buf.extend_from_slice(bytes);
        buf
    }

    /// Appends one byte.
    #[inline]
    pub fn push(&mut self, byte: u8) {
        self.inner.push(byte);
    }

    /// Appends `bytes`.
    #[inline]
    pub fn extend_from_slice(&mut self, bytes: &[u8]) {
        self.inner.extend_from_slice(bytes);
    }

    /// Reserves capacity for at least `additional` more bytes.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.inner.reserve(additional);
    }

    /// Resizes the buffer to `new_len`.
    #[inline]
    pub fn resize(&mut self, new_len: usize, value: u8) {
        self.inner.resize(new_len, value);
    }

    /// Number of bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the buffer is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Allocated capacity in bytes.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Clears bytes while keeping retained capacity accounted.
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Shortens the buffer to `len`.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.inner.truncate(len);
    }

    /// Shrinks capacity to fit `self.len()`, releasing excess bytes.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.inner.shrink_to_fit();
    }

    /// Immutable byte slice view.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.inner.as_slice()
    }

    /// Mutable byte slice view.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.inner.as_mut_slice()
    }
}

impl fmt::Debug for AccountingBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountingBuf")
            .field("len", &self.len())
            .field("capacity", &self.capacity())
            .finish()
    }
}

impl Deref for AccountingBuf {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl DerefMut for AccountingBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl AsRef<[u8]> for AccountingBuf {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for AccountingBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<[u8]> for AccountingBuf {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl Eq for AccountingBuf {}

#[cfg(feature = "std")]
impl io::Write for AccountingBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
