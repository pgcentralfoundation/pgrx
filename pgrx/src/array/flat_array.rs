#![deny(missing_docs)]
use crate::datum::{Array, BorrowDatum, Datum};
use crate::layout::{Align, Layout};
use crate::memcx::{MemCx, OutOfMemory};
use crate::nullable::{NullBitmap, NullLayout, Nullable};
use crate::palloc::PBox;
use crate::pgrx_sql_entity_graph::metadata::{
    ArgumentError, ReturnsError, ReturnsRef, SqlMappingRef, SqlTranslatable, array_argument_sql,
    array_return_sql,
};
use crate::toast::{Toast, Toasty};
use crate::{layout, pg_sys};
use core::iter::{ExactSizeIterator, FusedIterator};
use core::marker::PhantomData;
use core::{ffi, mem, ptr, slice};

use super::{Element, RawArray, Scalar};

/** `pg_sys::ArrayType` and its unsized varlena

# Safety
`&FlatArray<'_, T>` assumes its tail is the remainder of a Postgres array of element `T`.
*/
#[repr(C)]
#[derive(Debug)]
pub struct FlatArray<'mcx, T: ?Sized> {
    scalar: PhantomData<&'mcx T>,
    head: pg_sys::ArrayType,
    tail: [u8],
}

impl<'mcx, T> FlatArray<'mcx, T>
where
    T: ?Sized,
{
    fn as_raw(&self) -> RawArray {
        unsafe {
            let ptr = ptr::NonNull::new_unchecked(ptr::from_ref(self).cast_mut());
            RawArray::from_ptr(ptr.cast())
        }
    }

    /// Number of elements in the array, including nulls
    ///
    /// Note that for many arrays, this doesn't have a linear relationship with array byte-len.
    #[doc(alias = "cardinality")]
    pub fn nelems(&self) -> usize {
        self.as_raw().len()
    }

    /// Number of dimensions the array has
    ///
    /// This will be between `0` and `pg_sys::MAXDIM`.
    pub fn ndims(&self) -> usize {
        // SAFETY: FlatArray's reference guarantees its initialized ArrayType header.
        unsafe { pg_sys::ARR_NDIM!(&raw const self.head).get() as usize }
    }

    /// Does the array contain nulls?
    ///
    /// Note this is still `false` if the array has a null bitmap but no actual SQL-null elements.
    pub fn contains_nulls(&self) -> bool {
        // SAFETY: The bitmap lies in `self`, and a shared borrow cannot write to it.
        unsafe { self.as_raw().null_bitmap() }.is_some_and(|bitmap| bitmap.contains_nulls())
    }
}

// TODO: remove `non_exhaustive` when the errors have been worked out
/// Errors occurring when constructing fresh arrays
#[non_exhaustive]
#[derive(Debug)]
pub enum ArrayAllocError {
    /// Postgres has a maximum varlena size imit
    TooManyBytes,
    /// Postgres has a maximum array element limit
    TooManyElems,
    /// One or more dimensions are zero
    ZeroLenDim,
    /// There is insufficient memory in this context
    OutOfMemory,
}

const MAX_ALLOC_SIZE: usize = pg_sys::MaxAllocSize as usize;
const MAX_ARRAY_SIZE: usize = pg_sys::MaxArraySize as usize;
const MAX_DIMS: usize = pg_sys::MAXDIM as usize;
// COMPAT: this has to be the last field of ArrayType
const _ARRAY_TYPE_IS_PADDING_FREE: () = assert!(
    size_of::<pg_sys::ArrayType>()
        == (mem::offset_of!(pg_sys::ArrayType, elemtype) + size_of::<pg_sys::Oid>())
);
const _MAX_ARRAY_SIZE_FITS_CINT_MAX: () = assert!(ffi::c_int::MAX as usize >= MAX_ARRAY_SIZE);
const _MAX_ALLOC_SIZE_FITS_CINT_MAX: () = assert!(ffi::c_int::MAX as usize >= MAX_ALLOC_SIZE);

impl<'mcx, T> FlatArray<'mcx, T>
where
    T: Scalar + Sized,
{
    /// Create a zeroed array with arbitrary dimensions for sized, zeroable elements
    pub fn new_zeroed_in<'cx, const N: usize>(
        dim_lens: [usize; N],
        has_nulls: bool,
        memcx: &MemCx<'cx>,
    ) -> Result<PBox<'cx, FlatArray<'cx, T>>, ArrayAllocError> {
        let base_size = size_of::<pg_sys::ArrayType>();

        let ndims = N;
        if N == 0 {
            return FlatArray::new_empty(memcx);
        }
        const { assert!(N <= MAX_DIMS) };
        let native_ndims =
            ffi::c_int::try_from(ndims).map_err(|_| ArrayAllocError::TooManyElems)?;

        let dims_size = size_of::<ffi::c_int>() * ndims;
        let mut dim_ints = [0 as ffi::c_int; N];
        for (&dsize, dint) in dim_lens.iter().zip(dim_ints.iter_mut()) {
            if dsize == 0 {
                return Err(ArrayAllocError::ZeroLenDim);
            } else {
                *dint = ffi::c_int::try_from(dsize).map_err(|_| ArrayAllocError::TooManyElems)?;
            }
        }
        let mut product = 1 as ffi::c_int;
        let mut lbounds = [0 as ffi::c_int; N];
        for (&dim, lbound) in dim_lens.iter().zip(lbounds.iter_mut()) {
            // current lower bound is last product
            *lbound = product;
            // We handle the multiplication as usize, then use try_from to fit it down,
            // to avoid a risk of an unguarded overflow happening from casts
            product = if let Some(val) = dim.checked_mul(product as usize)
                && let Ok(val) = ffi::c_int::try_from(val)
            {
                val
            } else {
                return Err(ArrayAllocError::TooManyElems);
            };
        }
        let nelems = product as usize;
        if nelems > MAX_ARRAY_SIZE {
            return Err(ArrayAllocError::TooManyElems);
        }

        // ARR_OVERHEAD_WITHNULLS adds seven to its C int element count before division.
        // Check that arithmetic explicitly before invoking the original generated expression.
        product.checked_add(7).ok_or(ArrayAllocError::TooManyElems)?;
        let prefix_size = if has_nulls {
            pg_sys::ARR_OVERHEAD_WITHNULLS!(native_ndims, product).get() as usize
        } else {
            pg_sys::ARR_OVERHEAD_NONULLS!(native_ndims).get() as usize
        };
        const MAX_ELEM_ALIGN: usize = pg_sys::MAXIMUM_ALIGNOF as _;
        const { assert!(align_of::<T>() <= MAX_ELEM_ALIGN) };
        let size = size_of::<T>()
            .checked_mul(nelems)
            .and_then(|tail| prefix_size.checked_add(tail))
            .ok_or(ArrayAllocError::TooManyBytes)?;
        if size > MAX_ALLOC_SIZE {
            return Err(ArrayAllocError::TooManyBytes);
        }

        let dataoffset = if has_nulls {
            ffi::c_int::try_from(prefix_size).map_err(|_| ArrayAllocError::TooManyBytes)?
        } else {
            0
        };
        let elemtype = <T as Scalar>::OID;
        let tail_size = size - base_size;

        let ptr = alloc_zeroed_head(memcx, tail_size, native_ndims, dataoffset, elemtype)?;
        // SAFETY: we allocated enough for our dimensions and lbounds
        unsafe {
            ptr.byte_add(base_size).cast().write(dim_ints);
            ptr.byte_add(base_size + dims_size).cast().write(lbounds);
        }

        // SAFETY: size of the metadata matches the bytes of the varlena header,
        // and there is no padding in ArrayType to make any offsets incorrect
        Ok(unsafe { PBox::from_raw_in(FlatArray::cast_tailed(ptr), memcx) })
    }

    /// Allocate a 0-dimension array
    pub fn new_empty<'cx>(
        memcx: &MemCx<'cx>,
    ) -> Result<PBox<'cx, FlatArray<'cx, T>>, ArrayAllocError> {
        let nbytes = mem::size_of::<pg_sys::ArrayType>();
        let ptr = alloc_zeroed_head(memcx, 0, 0, 0, <T as Scalar>::OID)?;
        // SAFETY: it's valid, if 0-dimensional
        Ok(unsafe { PBox::from_raw_in(FlatArray::cast_tailed(ptr), memcx) })
    }

    /// Allocate an array sized to fit a slice and copy it
    ///
    /// This produces a 0-dimension array if the slice has 0 length. Otherwise it is 1-dimensional.
    pub fn new_from_slice<'cx>(
        data: &[T],
        memcx: &MemCx<'cx>,
    ) -> Result<PBox<'cx, FlatArray<'cx, T>>, ArrayAllocError> {
        match data.len() {
            0 => FlatArray::new_empty(memcx),
            len => {
                let mut array = FlatArray::new_zeroed_in([len], false, memcx)?;
                array.as_non_null_slice_mut().unwrap().copy_from_slice(data);
                Ok(array)
            }
        }
    }
}

impl<'mcx, T> FlatArray<'mcx, T>
where
    T: ?Sized + Element,
{
    /// Iterate all elements of the array, including nulls
    #[doc(alias = "unnest")]
    pub fn iter(&self) -> ArrayIter<'_, T> {
        let raw = self.as_raw();
        let nelems = raw.len();
        // SAFETY: The bitmap lies in `self`, which the iterator borrows, and a shared borrow of
        // an array cannot write to it.
        let nulls = unsafe { raw.null_bitmap_with_len(nelems) };
        self.iter_from(raw, nelems, nulls)
    }

    fn iter_from<'arr>(
        &'arr self,
        raw: RawArray,
        nelems: usize,
        nulls: Option<NullBitmap<'arr>>,
    ) -> ArrayIter<'arr, T> {
        let data = unsafe { ptr::NonNull::new_unchecked(raw.data_ptr().cast_mut()) };
        let arr = self;
        let index = 0;
        let offset = 0;
        let align = if T::FIXED_STRIDE.is_some() {
            // Unused when T::FIXED_STRIDE is known at compile time.
            Align::Byte
        } else {
            // SAFETY: self borrows an aligned initialized ArrayType header. from_ref
            // preserves its provenance, and the macro reads only the scalar element Oid.
            Layout::lookup_oid(pg_sys::Oid::from(unsafe {
                pg_sys::ARR_ELEMTYPE!(core::ptr::from_ref(&self.head)).get()
            }))
            .align
        };

        ArrayIter { data, nulls, nelems, arr, index, offset, align }
    }

    /// Iterate only non-null elements of the array
    ///
    /// This is permissive and disregards SQL-null elements entirely rather than causing a panic.
    /// It minimizes handling overhead for SQL nulls by avoiding per-element null-bitmap checks.
    pub fn iter_non_null(&self) -> impl Iterator<Item = &T> {
        let raw = self.as_raw();
        let nelems = raw.len();
        // SAFETY: The bitmap lies in `self`, which the iterator borrows, and a shared borrow of
        // an array cannot write to it.
        let nulls = unsafe { raw.null_bitmap_with_len(nelems) };
        let remaining = match nulls {
            None => nelems,
            Some(nulls) => nulls.count_valid(),
        };
        let data = unsafe { ptr::NonNull::new_unchecked(raw.data_ptr().cast_mut()) };
        let align = if T::FIXED_STRIDE.is_some() || remaining == 0 {
            Align::Byte
        } else {
            // SAFETY: self borrows an aligned initialized ArrayType header. from_ref
            // preserves its provenance, and the macro reads only the scalar element Oid.
            Layout::lookup_oid(pg_sys::Oid::from(unsafe {
                pg_sys::ARR_ELEMTYPE!(core::ptr::from_ref(&self.head)).get()
            }))
            .align
        };

        ArrayNonNullIter { data, offset: 0, remaining, align, _marker: PhantomData }
    }

    /// Borrow the nth element (0-indexed)
    ///
    /// `FlatArray::get` is `O(1)` for fixed-size, null-free elements, and may need to scan
    /// the null bitmap or iterate variable-sized elements in the general case.
    pub fn get(&self, index: usize) -> Option<Nullable<&T>> {
        let raw = self.as_raw();
        let nelems = raw.len();
        if index >= nelems {
            return None;
        }
        // SAFETY: `self` borrows the array for the returned lifetime, so the bitmap
        // and data remain alive and unmodified.
        let nulls = unsafe { raw.null_bitmap_with_len(nelems) };
        if let Some(stride) = T::FIXED_STRIDE {
            let offset = match nulls {
                None => index * stride,
                Some(nulls) => {
                    if nulls.is_null(index)? {
                        return Some(Nullable::Null);
                    }
                    nulls.count_valid_before(index) * stride
                }
            };
            // SAFETY: `index < nelems` and `T::FIXED_STRIDE` guarantees every non-null element
            // starts at `(preceding non-null count) * stride` within `self`'s data buffer,
            // properly aligned and initialized for `T`.
            let ptr = unsafe { ptr::NonNull::new_unchecked(raw.data_ptr().cast_mut()).add(offset) };
            return Some(Nullable::Valid(unsafe { T::borrow_unchecked(ptr) }));
        }

        if let Some(nulls) = nulls
            && nulls.is_null(index)?
        {
            return Some(Nullable::Null);
        }
        self.iter_from(raw, nelems, nulls).nth(index)
    }

    /// Obtain `&[T]` if the array has no nulls
    ///
    /// Note this treats the data as linear even if the array is multidimensional
    pub fn as_non_null_slice(&self) -> Option<&[T]>
    where
        T: Scalar,
    {
        if self.contains_nulls() {
            None
        } else {
            let raw = self.as_raw();
            // SAFETY: Sound if the bound of `T: Scalar` holds and the type fulfills those requirements
            Some(unsafe { slice::from_raw_parts(raw.data_ptr() as *const _, raw.len()) })
        }
    }

    /// Obtain `&mut [T]` if the array has no nulls
    ///
    /// Note this treats the data as linear even if the array is multidimensional
    pub fn as_non_null_slice_mut(&mut self) -> Option<&mut [T]>
    where
        T: Scalar,
    {
        if self.contains_nulls() {
            None
        } else {
            let elements = self.nelems();
            // SAFETY: We start with a valid ArrayType
            let data_ptr = unsafe { pg_sys::ARR_DATA_PTR!(&raw mut self.head).get().cast::<u8>() };
            // SAFETY: Sound if the bound of `T: Scalar` holds and there are no nulls
            Some(unsafe { slice::from_raw_parts_mut(data_ptr.cast(), elements) })
        }
    }

    /// A byte slice containing the null bitmap
    pub fn nullbitmap_bytes(&self) -> Option<&[u8]> {
        let len = self.nelems().div_ceil(8);

        // SAFETY: This obtains the nulls pointer from a function that must either
        // return a null pointer or a pointer to a valid null bitmap.
        unsafe {
            let nulls_ptr = pg_sys::ARR_NULLBITMAP!(ptr::addr_of!(self.head).cast_mut()).get();
            ptr::slice_from_raw_parts(nulls_ptr, len).as_ref()
        }
    }
}

// Internal constructors
impl<'mcx, T> FlatArray<'mcx, T>
where
    T: ?Sized,
{
    fn cast_tailed(ptr: ptr::NonNull<[u8]>) -> ptr::NonNull<FlatArray<'mcx, T>> {
        // SAFETY: round-tripped from NonNull
        unsafe { ptr::NonNull::new_unchecked(ptr.as_ptr() as *mut FlatArray<_>) }
    }
}

fn alloc_zeroed_head(
    memcx: &MemCx<'_>,
    tail_size: usize,
    ndim: ffi::c_int,
    dataoffset: i32,
    elemtype: pg_sys::Oid,
) -> Result<ptr::NonNull<[u8]>, ArrayAllocError> {
    let nbytes = size_of::<pg_sys::ArrayType>() + tail_size;
    let ptr = memcx.alloc_zeroed_bytes(nbytes)?;
    // SAFETY: We allocated at least the ArrayType's prefix of bytes
    unsafe {
        // COMPAT: write ArrayType so fields must be initialized even if ArrayType changes
        // SAFETY: _ARRAY_TYPE_IS_PADDING_FREE means we will not deinitialize any bytes
        ptr.cast().write(pg_sys::ArrayType { vl_len_: 0, dataoffset, ndim, elemtype });
        // SAFETY: The initialized ArrayType is aligned and its allocation contains nbytes.
        pg_sys::SET_VARSIZE_4B!(
            ptr.cast::<pg_sys::ArrayType>().as_ptr(),
            pg_sys::__pgrx_c_macros::CValue::<pg_sys::__pgrx_c_types::Size>::new(nbytes as _)
        )
        .get();
    }
    Ok(ptr::NonNull::slice_from_raw_parts(ptr, tail_size))
}

unsafe impl<T: ?Sized> BorrowDatum for FlatArray<'_, T> {
    const PASS: layout::PassBy = layout::PassBy::Ref;
    unsafe fn point_from(ptr: ptr::NonNull<u8>) -> ptr::NonNull<Self> {
        unsafe {
            // SAFETY: Element::point_from requires the initialized, complete varlena allocation.
            let size = pg_sys::VARSIZE_ANY!(ptr.as_ptr().cast::<pg_sys::varlena>()).get() as usize;
            let len = size - mem::size_of::<pg_sys::ArrayType>();
            ptr::NonNull::new_unchecked(
                ptr::slice_from_raw_parts_mut(ptr.as_ptr(), len) as *mut Self
            )
        }
    }
}

/// `T[]` in Postgres
///
/// As an unsized type, this relies on `impl<T> SqlTranslatable for &T where T: SqlTranslatable`.
unsafe impl<T> SqlTranslatable for FlatArray<'_, T>
where
    T: ?Sized + SqlTranslatable + Element,
{
    const TYPE_IDENT: &'static str = T::TYPE_IDENT;
    const TYPE_ORIGIN: pgrx_sql_entity_graph::metadata::TypeOrigin = T::TYPE_ORIGIN;
    const ARGUMENT_SQL: Result<SqlMappingRef, ArgumentError> = array_argument_sql(T::ARGUMENT_SQL);
    const RETURN_SQL: Result<ReturnsRef, ReturnsError> = array_return_sql(T::RETURN_SQL);
}

/// Iterator for arrays
#[derive(Clone)]
pub struct ArrayIter<'arr, T>
where
    T: ?Sized + Element,
{
    arr: &'arr FlatArray<'arr, T>,
    data: ptr::NonNull<u8>,
    nulls: Option<NullBitmap<'arr>>,
    nelems: usize,
    index: usize,
    offset: usize,
    align: Align,
}

impl<'arr, T> Iterator for ArrayIter<'arr, T>
where
    T: ?Sized + Element,
{
    type Item = Nullable<&'arr T>;

    #[inline]
    fn next(&mut self) -> Option<Nullable<&'arr T>> {
        if self.index >= self.nelems {
            return None;
        }
        let is_null = match self.nulls {
            Some(nulls) => nulls.is_null(self.index).unwrap(),
            None => false,
        };
        // note the index freezes when we reach the end, fusing the iterator
        self.index += 1;

        if is_null {
            // note that we do NOT offset when the value is a null!
            Some(Nullable::Null)
        } else {
            let borrow = unsafe { T::borrow_unchecked(self.data.add(self.offset)) };
            // As we always have a borrow, we just ask Rust what the array element's size is
            let stride = match T::FIXED_STRIDE {
                Some(stride) => stride,
                None => self.align.pad(mem::size_of_val(borrow)),
            };
            self.offset += stride;
            Some(Nullable::Valid(borrow))
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.nelems - self.index;
        (remaining, Some(remaining))
    }

    #[inline]
    fn nth(&mut self, n: usize) -> Option<Nullable<&'arr T>> {
        let Some(stride) = T::FIXED_STRIDE else {
            for _ in 0..n {
                self.next()?;
            }
            return self.next();
        };
        let remaining = self.nelems - self.index;
        if n >= remaining {
            self.index = self.nelems;
            return None;
        }
        let target = self.index + n;
        let valid_skipped = match self.nulls {
            None => n,
            Some(nulls) => {
                let skipped =
                    nulls.count_valid_before(target) - nulls.count_valid_before(self.index);
                if nulls.is_null(target).unwrap() {
                    self.index = target + 1;
                    self.offset += skipped * stride;
                    return Some(Nullable::Null);
                }
                skipped
            }
        };
        self.index = target + 1;
        // SAFETY: `target < self.nelems` is non-null, and `self.offset + valid_skipped * stride`
        // points to that element inside the `FlatArray` data buffer.
        let borrow =
            unsafe { T::borrow_unchecked(self.data.add(self.offset + valid_skipped * stride)) };
        self.offset += (valid_skipped + 1) * stride;
        Some(Nullable::Valid(borrow))
    }
}

/// Iterator over non-null elements of a [`FlatArray`].
#[derive(Clone)]
struct ArrayNonNullIter<'arr, T>
where
    T: ?Sized + Element,
{
    data: ptr::NonNull<u8>,
    offset: usize,
    remaining: usize,
    align: Align,
    _marker: PhantomData<&'arr T>,
}

impl<'arr, T> Iterator for ArrayNonNullIter<'arr, T>
where
    T: ?Sized + Element,
{
    type Item = &'arr T;

    #[inline]
    fn next(&mut self) -> Option<&'arr T> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        // SAFETY: `self.remaining` counts unconsumed non-null elements packed contiguously from
        // `self.data`, so `self.data.add(self.offset)` points to a valid initialized `T`.
        let borrow = unsafe { T::borrow_unchecked(self.data.add(self.offset)) };
        let stride = match T::FIXED_STRIDE {
            Some(stride) => stride,
            None => self.align.pad(mem::size_of_val(borrow)),
        };
        self.offset += stride;
        Some(borrow)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }

    #[inline]
    fn nth(&mut self, n: usize) -> Option<&'arr T> {
        let Some(stride) = T::FIXED_STRIDE else {
            for _ in 0..n {
                self.next()?;
            }
            return self.next();
        };
        if n >= self.remaining {
            self.remaining = 0;
            return None;
        }
        self.remaining -= n + 1;
        self.offset += n * stride;
        // SAFETY: `n < self.remaining` before decrement, so `self.data.add(self.offset)`
        // points to an initialized non-null `T` within the `FlatArray` data buffer.
        let borrow = unsafe { T::borrow_unchecked(self.data.add(self.offset)) };
        self.offset += stride;
        Some(borrow)
    }
}

impl<'arr, T> ExactSizeIterator for ArrayNonNullIter<'arr, T> where T: ?Sized + Element {}
impl<'arr, T> FusedIterator for ArrayNonNullIter<'arr, T> where T: ?Sized + Element {}

impl<'arr, 'mcx, T> IntoIterator for &'arr FlatArray<'mcx, T>
where
    T: ?Sized + Element,
{
    type IntoIter = ArrayIter<'arr, T>;
    type Item = Nullable<&'arr T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'arr, T> ExactSizeIterator for ArrayIter<'arr, T> where T: ?Sized + Element {}
impl<'arr, T> FusedIterator for ArrayIter<'arr, T> where T: ?Sized + Element {}

impl From<OutOfMemory> for ArrayAllocError {
    fn from(value: OutOfMemory) -> Self {
        ArrayAllocError::OutOfMemory
    }
}
