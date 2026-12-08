//! Zero-copy typed slice backing (`Owned(Vec<T>)` or `mmap`-backed `.rlay` region).

use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::marker::PhantomData;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

use bytemuck::Pod;
#[cfg(not(target_arch = "wasm32"))]
use memmap2::Mmap;

/// Contiguous immutable storage for `Pod` arrays backed either by an owned `Vec<T>` (after
/// cold GDSII parse) or directly by a read-only `mmap` slice of a `.rlay` cache file.
pub enum SliceStore<T: Pod> {
    /// Heap-allocated vector built during cold parse / index build.
    Owned(Vec<T>),
    /// Zero-copy region inside a shared read-only `.rlay` memory mapping.
    #[cfg(not(target_arch = "wasm32"))]
    Mapped {
        /// Shared handle keeping the underlying memory map alive.
        mmap: Arc<Mmap>,
        /// Byte offset from the start of `mmap` (guaranteed aligned to `align_of::<T>()`).
        byte_offset: usize,
        /// Number of `T` elements.
        len: usize,
        /// Marker binding element type.
        _marker: PhantomData<T>,
    },
}

impl<T: Pod> fmt::Debug for SliceStore<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Owned(v) => f
                .debug_struct("SliceStore::Owned")
                .field("len", &v.len())
                .finish(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mapped {
                byte_offset, len, ..
            } => f
                .debug_struct("SliceStore::Mapped")
                .field("byte_offset", byte_offset)
                .field("len", len)
                .finish(),
        }
    }
}

impl<T: Pod> Default for SliceStore<T> {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl<T: Pod> SliceStore<T> {
    /// Creates an owned store from a `Vec<T>`.
    #[must_use]
    pub const fn owned(vec: Vec<T>) -> Self {
        Self::Owned(vec)
    }

    /// Creates a zero-copy mapped store over `mmap[byte_offset..byte_offset + len * size_of::<T>()]`.
    ///
    /// Returns `None` if bounds or alignment constraints are not met.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn from_mmap(mmap: Arc<Mmap>, byte_offset: usize, len: usize) -> Option<Self> {
        let byte_len = len.checked_mul(size_of::<T>())?;
        let end = byte_offset.checked_add(byte_len)?;
        if end > mmap.len() {
            return None;
        }
        let ptr = mmap.as_ptr().wrapping_add(byte_offset) as usize;
        if !ptr.is_multiple_of(align_of::<T>()) {
            return None;
        }
        Some(Self::Mapped {
            mmap,
            byte_offset,
            len,
            _marker: PhantomData,
        })
    }

    /// Returns a zero-copy `&[T]` view over the backing store.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        match self {
            Self::Owned(v) => v.as_slice(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mapped {
                mmap,
                byte_offset,
                len,
                ..
            } => {
                let byte_len = len * size_of::<T>();
                let bytes = &mmap[*byte_offset..*byte_offset + byte_len];
                bytemuck::cast_slice(bytes)
            }
        }
    }

    /// Number of elements in the store.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mapped { len, .. } => *len,
        }
    }

    /// Returns `true` if the store contains zero elements.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total byte size of the stored elements.
    #[inline]
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.len() * size_of::<T>()
    }
}
