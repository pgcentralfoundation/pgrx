//LICENSE Portions Copyright 2019-2021 ZomboDB, LLC.
//LICENSE
//LICENSE Portions Copyright 2021-2023 Technology Concepts & Design, Inc.
//LICENSE
//LICENSE Portions Copyright 2023-2023 PgCentral Foundation, Inc. <contact@pgcentral.org>
//LICENSE
//LICENSE All rights reserved.
//LICENSE
//LICENSE Use of this source code is governed by the MIT license that can be found in the LICENSE file.
#![allow(unused_imports)]
use core::ffi::CStr;
use pgrx::Json;
use pgrx::PostgresEnum;
use pgrx::array::{FlatArray, RawArray};
use pgrx::memcx::MemCx;
use pgrx::nullable::Nullable;
use pgrx::palloc::PBox;
use pgrx::prelude::*;
use serde::Serialize;
use serde_json::json;

#[pg_extern]
fn return_box_array<'mcx>(memcx: &MemCx<'mcx>) -> PBox<'mcx, FlatArray<'mcx, i32>> {
    FlatArray::new_zeroed_in([1; 1], false, memcx).unwrap()
}

#[pg_extern(name = "borrow_sum_array")]
fn borrow_sum_array_i32(values: &FlatArray<'_, i32>) -> i32 {
    // we implement it this way so we can trap an overflow (as we have a test for this) and
    // catch it correctly in both --debug and --release modes
    let mut sum = 0_i32;
    for v in values {
        let v = v.into_option().copied().unwrap_or(0);
        let (val, overflow) = sum.overflowing_add(v);
        if overflow {
            panic!("attempt to add with overflow");
        } else {
            sum = val;
        }
    }
    sum
}

#[pg_extern(name = "borrow_sum_array")]
fn borrow_sum_array_i64(values: &FlatArray<'_, i64>) -> i64 {
    values.iter().map(|v| v.into_option().copied().unwrap_or(0i64)).sum()
}

#[pg_extern]
fn borrow_count_true(values: &FlatArray<'_, bool>) -> i32 {
    values.iter().filter(|b| b.into_option().copied().unwrap_or(false)).count() as i32
}

#[pg_extern]
fn borrow_count_nulls(values: &FlatArray<'_, i32>) -> i32 {
    values.iter().map(|v| v.as_option().is_none()).filter(|v| *v).count() as i32
}

#[pg_extern]
fn borrow_optional_array_arg(values: Option<&FlatArray<'_, f32>>) -> f32 {
    values.unwrap().iter().map(|v| v.into_option().copied().unwrap_or(0f32)).sum()
}

#[pg_extern]
fn borrow_optional_array_with_default(
    values: default!(Option<&FlatArray<'_, i32>>, "NULL"),
) -> i32 {
    values.unwrap().iter().map(|v| v.into_option().copied().unwrap_or(0)).sum()
}

// FIXME: replace with Text
// #[pg_extern]
// fn borrow_serde_serialize_array<'dat>(values: &FlatArray<'dat, &'dat str>) -> Json {
//     Json(json! { { "values": values } })
// }

#[pg_extern]
fn borrow_serde_serialize_array_i32(values: &FlatArray<'_, i32>) -> Json {
    let values = values.into_iter().map(|v| v.into_option()).collect::<Vec<Option<_>>>();
    Json(json! { { "values": values } })
}

#[pg_extern]
fn borrow_return_text_array() -> Vec<&'static str> {
    vec!["a", "b", "c", "d"]
}

#[pg_extern]
fn borrow_return_zero_length_vec() -> Vec<i32> {
    Vec::new()
}

#[pg_extern]
fn borrow_get_arr_nelems(arr: &FlatArray<'_, i32>) -> libc::c_int {
    arr.nelems() as _
}

#[pg_extern]
fn borrow_get_arr_data_ptr_nth_elem(arr: &FlatArray<'_, i32>, elem: i32) -> Option<i32> {
    arr.get(elem as usize).unwrap().into_option().copied()
}

#[pg_extern]
fn borrow_display_get_arr_nullbitmap(arr: &FlatArray<'_, i32>) -> String {
    if let Some(slice) = arr.nullbitmap_bytes() {
        // SAFETY: If the test has gotten this far, the ptr is good for 0+ bytes,
        // so reborrow NonNull<[u8]> as &[u8] for the hot second we're looking at it.
        // might panic if the array is len 0
        format!("{:#010b}", slice[0])
    } else {
        String::from("")
    }
}

#[pg_extern]
fn borrow_get_arr_ndim(arr: &FlatArray<'_, i32>) -> libc::c_int {
    // SAFETY: This is a valid FlatArrayType and it's just a field access.
    arr.ndims() as libc::c_int
}

// This deliberately iterates the FlatArray.
// Because FlatArray::iter currently iterates the FlatArray as Datums, this is guaranteed to be "bug-free" regarding size.
#[pg_extern]
fn borrow_arr_mapped_vec(arr: &FlatArray<'_, i32>) -> Vec<i32> {
    arr.iter().filter_map(|x| x.into_option()).copied().collect()
}

/// Naive conversion.
#[pg_extern]
#[allow(deprecated)]
fn borrow_arr_into_vec(arr: &FlatArray<'_, i32>) -> Vec<i32> {
    arr.iter_non_null().copied().collect()
}

#[pg_extern]
#[allow(deprecated)]
fn borrow_arr_sort_uniq(arr: &FlatArray<'_, i32>) -> Vec<i32> {
    let mut v: Vec<i32> = arr.iter_non_null().copied().collect();
    v.sort();
    v.dedup();
    v
}

#[pg_extern]
fn borrow_validate_cstring_array(
    a: &FlatArray<'_, CStr>,
) -> std::result::Result<bool, Box<dyn std::error::Error>> {
    assert_eq!(
        a.iter().map(|v| v.into_option()).collect::<Vec<_>>(),
        vec![
            Some(c"one"),
            Some(c"two"),
            None,
            Some(c"four"),
            Some(c"five"),
            None,
            Some(c"seven"),
            None,
            None
        ]
    );
    Ok(true)
}

#[pg_extern]
fn new_array<'cx>(memcx: &'cx MemCx<'cx>) -> PBox<'cx, FlatArray<'cx, i32>> {
    let mut array = FlatArray::new_zeroed_in([3, 4], false, memcx).unwrap();
    for (i, elem) in array.as_non_null_slice_mut().unwrap().iter_mut().enumerate() {
        *elem = i as i32;
    }
    array
}

#[pg_extern]
fn borrow_get_i16(arr: &FlatArray<'_, i16>, idx: i64) -> Option<Option<i16>> {
    usize::try_from(idx).ok().and_then(|i| arr.get(i).map(|v| v.into_option().copied()))
}

#[pg_extern]
fn borrow_get_i32(arr: &FlatArray<'_, i32>, idx: i64) -> Option<Option<i32>> {
    usize::try_from(idx).ok().and_then(|i| arr.get(i).map(|v| v.into_option().copied()))
}

#[pg_extern]
fn borrow_get_i64(arr: &FlatArray<'_, i64>, idx: i64) -> Option<Option<i64>> {
    usize::try_from(idx).ok().and_then(|i| arr.get(i).map(|v| v.into_option().copied()))
}

#[pg_extern]
fn borrow_get_f64(arr: &FlatArray<'_, f64>, idx: i64) -> Option<Option<f64>> {
    usize::try_from(idx).ok().and_then(|i| arr.get(i).map(|v| v.into_option().copied()))
}

#[pg_extern]
fn borrow_get_bool(arr: &FlatArray<'_, bool>, idx: i64) -> Option<Option<bool>> {
    usize::try_from(idx).ok().and_then(|i| arr.get(i).map(|v| v.into_option().copied()))
}

#[pg_extern]
fn borrow_iter_non_null_bool(arr: &FlatArray<'_, bool>) -> Vec<bool> {
    arr.iter_non_null().copied().collect()
}

#[pg_extern]
fn borrow_iter_non_null_i64(arr: &FlatArray<'_, i64>) -> Vec<i64> {
    arr.iter_non_null().copied().collect()
}

#[pg_extern]
fn borrow_iter_non_null_f64(arr: &FlatArray<'_, f64>) -> Vec<f64> {
    arr.iter_non_null().copied().collect()
}

#[pg_extern]
fn borrow_validate_timetz_array(arr: &FlatArray<'_, pgrx::datum::TimeWithTimeZone>) -> bool {
    let via_get: Vec<_> =
        (0..arr.nelems()).map(|i| arr.get(i).unwrap().into_option().copied()).collect();
    let via_iter: Vec<_> = arr.iter().map(|v| v.into_option().copied()).collect();
    let via_non_null: Vec<_> = arr.iter_non_null().copied().collect();
    let expected_non_null: Vec<_> = via_iter.iter().flatten().copied().collect();
    via_get == via_iter && via_non_null == expected_non_null && arr.get(arr.nelems()).is_none()
}

#[pg_extern]
fn borrow_validate_cstring_get_and_non_null(arr: &FlatArray<'_, CStr>) -> bool {
    let via_get: Vec<_> = (0..arr.nelems())
        .map(|i| arr.get(i).unwrap().into_option().map(|c| c.to_owned()))
        .collect();
    let via_iter: Vec<_> = arr.iter().map(|v| v.into_option().map(|c| c.to_owned())).collect();
    let via_non_null: Vec<_> = arr.iter_non_null().map(|c| c.to_owned()).collect();
    let expected_non_null: Vec<_> = via_iter.iter().flatten().cloned().collect();
    via_get == via_iter
        && via_non_null == expected_non_null
        && arr.get(arr.nelems()).is_none()
        && arr.get(usize::MAX).is_none()
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use crate as pgrx_unit_tests;

    use super::*;
    use pgrx::array::ArrayAllocError;
    use pgrx::datum::DatumWithOid;
    use pgrx::memcx;
    use pgrx::prelude::*;
    use pgrx::{IntoDatum, Json};
    use serde_json::json;

    #[pg_test]
    fn read_array_back() {
        memcx::current_context(|memcx| {
            let array = new_array(memcx);
            for (i, elem) in array.iter_non_null().enumerate() {
                assert_eq!(i as i32, *elem);
            }
            let elems = array.nelems();
            assert_eq!(array.iter_non_null().count(), elems);
        })
    }

    #[pg_test]
    fn error_cases() {
        memcx::current_context(|memcx| {
            let result = FlatArray::<i32>::new_zeroed_in([i32::MAX as usize], false, memcx);
            assert!(match result {
                Err(ArrayAllocError::TooManyElems) => true,
                _ => false,
            });
            let result = FlatArray::<i32>::new_zeroed_in([i32::MAX as usize + 1], false, memcx);
            assert!(match result {
                Err(ArrayAllocError::TooManyElems) => true,
                _ => false,
            });
            let result = FlatArray::<i32>::new_zeroed_in([0], false, memcx);
            assert!(match result {
                Err(ArrayAllocError::ZeroLenDim) => true,
                _ => false,
            });
            let result = FlatArray::<i64>::new_zeroed_in(
                // this is just under the element limit, but it remains too big to allocate
                [pg_sys::MaxArraySize as usize - 1],
                true,
                memcx,
            );
            assert!(match result {
                Err(ArrayAllocError::TooManyBytes) => true,
                _ => false,
            });
        })
    }

    #[pg_test]
    fn borrow_test_sum_array_i32() {
        let sum = Spi::get_one::<i32>("SELECT borrow_sum_array(ARRAY[1,2,3]::integer[])");
        assert_eq!(sum, Ok(Some(6)));
    }

    #[pg_test]
    fn borrow_test_sum_array_i64() {
        let sum = Spi::get_one::<i64>("SELECT borrow_sum_array(ARRAY[1,2,3]::bigint[])");
        assert_eq!(sum, Ok(Some(6)));
    }

    #[pg_test(expected = "attempt to add with overflow")]
    fn borrow_test_sum_array_i32_overflow() -> Result<Option<i64>, pgrx::spi::Error> {
        Spi::get_one::<i64>(
            "SELECT borrow_sum_array(a) FROM (SELECT array_agg(s) a FROM generate_series(1, 1000000) s) x;",
        )
    }

    #[pg_test]
    fn borrow_test_count_true() {
        let cnt = Spi::get_one::<i32>("SELECT borrow_count_true(ARRAY[true, true, false, true])");
        assert_eq!(cnt, Ok(Some(3)));
    }

    #[pg_test]
    fn borrow_test_count_nulls() {
        let cnt =
            Spi::get_one::<i32>("SELECT borrow_count_nulls(ARRAY[NULL, 1, 2, NULL]::integer[])");
        assert_eq!(cnt, Ok(Some(2)));
    }

    #[pg_test]
    fn borrow_test_optional_array() {
        let sum = Spi::get_one::<f32>("SELECT borrow_optional_array_arg(ARRAY[1,2,3]::real[])");
        assert_eq!(sum, Ok(Some(6f32)));
    }

    // TODO: fix this test by redesigning SPI.
    // #[pg_test]
    // fn borrow_test_serde_serialize_array() -> Result<(), pgrx::spi::Error> {
    //     let json = Spi::get_one::<Json>(
    //         "SELECT borrow_serde_serialize_array(ARRAY['one', null, 'two', 'three'])",
    //     )?
    //     .expect("returned json was null");
    //     assert_eq!(json.0, json! {{"values": ["one", null, "two", "three"]}});
    //     Ok(())
    // }

    #[pg_test]
    fn borrow_test_optional_array_with_default() {
        let sum = Spi::get_one::<i32>("SELECT borrow_optional_array_with_default(ARRAY[1,2,3])");
        assert_eq!(sum, Ok(Some(6)));
    }

    #[pg_test]
    fn borrow_test_serde_serialize_array_i32() -> Result<(), pgrx::spi::Error> {
        let json = Spi::get_one::<Json>(
            "SELECT borrow_serde_serialize_array_i32(ARRAY[1, null, 2, 3, null, 4, 5])",
        )?
        .expect("returned json was null");
        assert_eq!(json.0, json! {{"values": [1,null,2,3,null,4, 5]}});
        Ok(())
    }

    #[pg_test]
    fn borrow_test_return_text_array() {
        let rc = Spi::get_one::<bool>("SELECT ARRAY['a', 'b', 'c', 'd'] = return_text_array();");
        assert_eq!(rc, Ok(Some(true)));
    }

    #[pg_test]
    fn borrow_test_return_zero_length_vec() {
        let rc = Spi::get_one::<bool>("SELECT ARRAY[]::integer[] = return_zero_length_vec();");
        assert_eq!(rc, Ok(Some(true)));
    }

    #[pg_test]
    fn borrow_test_slice_to_array() -> Result<(), pgrx::spi::Error> {
        let owned_vec = vec![Some(1), None, Some(2), Some(3), None, Some(4), Some(5)];
        let args = unsafe {
            [DatumWithOid::new(
                owned_vec.as_slice().into_datum(),
                PgBuiltInOids::INT4ARRAYOID.value(),
            )]
        };
        let json = Spi::connect(|client| {
            client
                .select("SELECT borrow_serde_serialize_array_i32($1)", None, &args)?
                .first()
                .get_one::<Json>()
        })?
        .expect("Failed to return json even though it's right there ^^");
        assert_eq!(json.0, json! {{"values": [1, null, 2, 3, null, 4, 5]}});
        Ok(())
    }

    #[pg_test]
    fn borrow_test_arr_data_ptr() {
        let len = Spi::get_one::<i32>("SELECT borrow_get_arr_nelems('{1,2,3,4,5}'::int[])");
        assert_eq!(len, Ok(Some(5)));
    }

    #[pg_test]
    fn borrow_test_get_arr_data_ptr_nth_elem() {
        let nth =
            Spi::get_one::<i32>("SELECT borrow_get_arr_data_ptr_nth_elem('{1,2,3,4,5}'::int[], 2)");
        assert_eq!(nth, Ok(Some(3)));
    }

    #[pg_test]
    fn borrow_test_display_get_arr_nullbitmap() -> Result<(), pgrx::spi::Error> {
        let bitmap_str = Spi::get_one::<String>(
            "SELECT borrow_display_get_arr_nullbitmap(ARRAY[1,NULL,3,NULL,5]::int[])",
        )?
        .expect("datum was null");

        assert_eq!(bitmap_str, "0b00010101");

        let bitmap_str = Spi::get_one::<String>(
            "SELECT borrow_display_get_arr_nullbitmap(ARRAY[1,2,3,4,5]::int[])",
        )?
        .expect("datum was null");

        assert_eq!(bitmap_str, "");
        Ok(())
    }

    #[pg_test]
    fn borrow_test_get_arr_ndim() -> Result<(), pgrx::spi::Error> {
        let ndim = Spi::get_one::<i32>("SELECT borrow_get_arr_ndim(ARRAY[1,2,3,4,5]::int[])")?
            .expect("datum was null");

        assert_eq!(ndim, 1);

        let ndim = Spi::get_one::<i32>("SELECT borrow_get_arr_ndim('{{1,2,3},{4,5,6}}'::int[])")?
            .expect("datum was null");

        assert_eq!(ndim, 2);
        Ok(())
    }

    #[pg_test]
    fn borrow_test_arr_to_vec() {
        let result =
            Spi::get_one::<Vec<i32>>("SELECT borrow_arr_mapped_vec(ARRAY[3,2,2,1]::integer[])");
        let other =
            Spi::get_one::<Vec<i32>>("SELECT borrow_arr_into_vec(ARRAY[3,2,2,1]::integer[])");
        // One should be equivalent to the canonical form.
        assert_eq!(result, Ok(Some(vec![3, 2, 2, 1])));
        // And they should be equal to each other.
        assert_eq!(result, other);
    }

    #[pg_test]
    fn borrow_test_arr_sort_uniq() {
        let result =
            Spi::get_one::<Vec<i32>>("SELECT borrow_arr_sort_uniq(ARRAY[3,2,2,1]::integer[])");
        assert_eq!(result, Ok(Some(vec![1, 2, 3])));
    }

    #[pg_test]
    fn borrow_test_arr_sort_uniq_with_null() {
        let result =
            Spi::get_one::<Vec<i32>>("SELECT borrow_arr_sort_uniq(ARRAY[3,2,NULL,2,1]::integer[])");
        assert_eq!(result, Ok(Some(vec![1, 2, 3])));
    }

    #[pg_test]
    fn borrow_test_cstring_array() -> Result<(), pgrx::spi::Error> {
        let strings = Spi::get_one::<bool>("SELECT borrow_validate_cstring_array(ARRAY['one', 'two', NULL, 'four', 'five', NULL, 'seven', NULL, NULL]::cstring[])")?.expect("datum was NULL");
        assert_eq!(strings, true);
        Ok(())
    }

    #[pg_test]
    fn borrow_test_fixed_scalars_get_and_iter_non_null() -> Result<(), pgrx::spi::Error> {
        // Null-free fixed-size scalars: i16, i32, i64, f64, bool
        assert_eq!(
            Spi::get_one::<i16>("SELECT borrow_get_i16(ARRAY[10, 20, 30]::int2[], 2)")?,
            Some(30)
        );
        assert_eq!(
            Spi::get_one::<i16>("SELECT borrow_get_i16(ARRAY[10, 20, 30]::int2[], 3)")?,
            None
        );
        assert_eq!(
            Spi::get_one::<i32>("SELECT borrow_get_i32(ARRAY[1, 2, 3, 4]::int4[], 0)")?,
            Some(1)
        );
        assert_eq!(
            Spi::get_one::<i32>("SELECT borrow_get_i32(ARRAY[1, 2, 3, 4]::int4[], 4)")?,
            None
        );
        assert_eq!(
            Spi::get_one::<i64>("SELECT borrow_get_i64(ARRAY[100, 200]::int8[], 1)")?,
            Some(200)
        );
        assert_eq!(
            Spi::get_one::<Vec<i64>>("SELECT borrow_iter_non_null_i64(ARRAY[100, 200]::int8[])")?,
            Some(vec![100, 200])
        );
        assert_eq!(
            Spi::get_one::<f64>("SELECT borrow_get_f64(ARRAY[1.5, 2.5, 3.5]::float8[], 1)")?,
            Some(2.5)
        );
        assert_eq!(
            Spi::get_one::<Vec<f64>>(
                "SELECT borrow_iter_non_null_f64(ARRAY[1.5, 2.5, 3.5]::float8[])"
            )?,
            Some(vec![1.5, 2.5, 3.5])
        );
        assert_eq!(
            Spi::get_one::<bool>("SELECT borrow_get_bool(ARRAY[true, false, true]::bool[], 1)")?,
            Some(false)
        );
        assert_eq!(
            Spi::get_one::<Vec<bool>>(
                "SELECT borrow_iter_non_null_bool(ARRAY[true, false, true]::bool[])"
            )?,
            Some(vec![true, false, true])
        );

        // Nullable patterns: start, middle, end, all-null, and bitmap-with-no-nulls
        assert_eq!(
            Spi::get_one::<i32>(
                "SELECT borrow_get_i32(ARRAY[NULL, 10, NULL, 20, NULL]::int4[], 0)"
            )?,
            None
        );
        assert_eq!(
            Spi::get_one::<i32>(
                "SELECT borrow_get_i32(ARRAY[NULL, 10, NULL, 20, NULL]::int4[], 1)"
            )?,
            Some(10)
        );
        assert_eq!(
            Spi::get_one::<i32>(
                "SELECT borrow_get_i32(ARRAY[NULL, 10, NULL, 20, NULL]::int4[], 3)"
            )?,
            Some(20)
        );
        assert_eq!(
            Spi::get_one::<i32>(
                "SELECT borrow_get_i32(ARRAY[NULL, 10, NULL, 20, NULL]::int4[], 4)"
            )?,
            None
        );
        assert_eq!(
            Spi::get_one::<Vec<i32>>(
                "SELECT borrow_arr_into_vec(ARRAY[NULL, 10, NULL, 20, NULL]::int4[])"
            )?,
            Some(vec![10, 20])
        );
        assert_eq!(
            Spi::get_one::<Vec<i32>>(
                "SELECT borrow_arr_into_vec(ARRAY[NULL, NULL, NULL]::int4[])"
            )?,
            Some(vec![])
        );
        assert_eq!(
            Spi::get_one::<Vec<i32>>(
                "SELECT borrow_arr_into_vec(array_remove(ARRAY[1, NULL, 2, 3], NULL))"
            )?,
            Some(vec![1, 2, 3])
        );

        // Empty arrays
        assert_eq!(Spi::get_one::<i32>("SELECT borrow_get_i32(ARRAY[]::int4[], 0)")?, None);
        assert_eq!(
            Spi::get_one::<Vec<i32>>("SELECT borrow_arr_into_vec(ARRAY[]::int4[])")?,
            Some(vec![])
        );

        // Multidimensional arrays (null-free and nullable)
        assert_eq!(
            Spi::get_one::<i32>("SELECT borrow_get_i32('{{1,2,3},{4,5,6}}'::int4[], 4)")?,
            Some(5)
        );
        assert_eq!(
            Spi::get_one::<i32>("SELECT borrow_get_i32('{{1,2,3},{4,5,6}}'::int4[], 6)")?,
            None
        );
        assert_eq!(
            Spi::get_one::<Vec<i32>>("SELECT borrow_arr_into_vec('{{1,2,3},{4,5,6}}'::int4[])")?,
            Some(vec![1, 2, 3, 4, 5, 6])
        );
        assert_eq!(
            Spi::get_one::<i32>("SELECT borrow_get_i32('{{NULL,2},{3,NULL},{5,6}}'::int4[], 2)")?,
            Some(3)
        );
        assert_eq!(
            Spi::get_one::<Vec<i32>>(
                "SELECT borrow_arr_into_vec('{{NULL,2},{3,NULL},{5,6}}'::int4[])"
            )?,
            Some(vec![2, 3, 5, 6])
        );

        // TimeWithTimeZone (12-byte typlen, 8-byte typalign => 16-byte stride)
        assert_eq!(
            Spi::get_one::<bool>(
                "SELECT borrow_validate_timetz_array(ARRAY['12:00:00+00'::timetz, NULL, '13:30:00+02'::timetz])"
            )?,
            Some(true)
        );
        assert_eq!(
            Spi::get_one::<bool>(
                "SELECT borrow_validate_timetz_array(ARRAY['12:00:00+00'::timetz, '13:30:00+02'::timetz])"
            )?,
            Some(true)
        );

        // Variable-length CStr: empty, null-free, nullable (start/middle/end), all-null
        assert_eq!(
            Spi::get_one::<bool>(
                "SELECT borrow_validate_cstring_get_and_non_null(ARRAY[]::cstring[])"
            )?,
            Some(true)
        );
        assert_eq!(
            Spi::get_one::<bool>(
                "SELECT borrow_validate_cstring_get_and_non_null(ARRAY['alpha', 'beta', 'gamma']::cstring[])"
            )?,
            Some(true)
        );
        assert_eq!(
            Spi::get_one::<bool>(
                "SELECT borrow_validate_cstring_get_and_non_null(ARRAY[NULL, 'a', NULL, 'bc', NULL]::cstring[])"
            )?,
            Some(true)
        );
        assert_eq!(
            Spi::get_one::<bool>(
                "SELECT borrow_validate_cstring_get_and_non_null(ARRAY[NULL, NULL]::cstring[])"
            )?,
            Some(true)
        );
        Ok(())
    }

    #[pg_test]
    fn borrow_test_iter_nth_and_large_bitmap() -> Result<(), pgrx::spi::Error> {
        // Large array (> 64 elements, spanning multiple u64 bitmap words) + ArrayIter::nth / len
        memcx::current_context(|memcx| {
            let mut arr = FlatArray::<i64>::new_zeroed_in([3, 50], false, memcx).unwrap();
            for (i, slot) in arr.as_non_null_slice_mut().unwrap().iter_mut().enumerate() {
                *slot = (i as i64) * 7;
            }
            assert_eq!(arr.get(0), Some(Nullable::Valid(&0)));
            assert_eq!(arr.get(149), Some(Nullable::Valid(&(149 * 7))));
            assert_eq!(arr.get(150), None);
            assert_eq!(arr.get(usize::MAX), None);

            let mut it = arr.iter();
            assert_eq!(it.len(), 150);
            assert_eq!(it.nth(69), Some(Nullable::Valid(&(69 * 7))));
            assert_eq!(it.len(), 80);
            assert_eq!(it.next(), Some(Nullable::Valid(&(70 * 7))));
            assert_eq!(it.nth(100), None);
            assert_eq!(it.len(), 0);

            let mut non_null_it = arr.iter_non_null();
            assert_eq!(non_null_it.nth(140), Some(&(140 * 7)));
            assert_eq!(non_null_it.next(), Some(&(141 * 7)));
            assert_eq!(non_null_it.count(), 8);

            // Empty FlatArray::new_empty
            let empty = FlatArray::<i32>::new_empty(memcx).unwrap();
            assert_eq!(empty.get(0), None);
            assert_eq!(empty.iter().len(), 0);
            assert_eq!(empty.iter_non_null().count(), 0);

            // All-null FlatArray::new_zeroed_in(..., true)
            let all_null = FlatArray::<i32>::new_zeroed_in([135], true, memcx).unwrap();
            assert!(all_null.contains_nulls());
            assert!(matches!(all_null.get(0), Some(Nullable::Null)));
            assert!(matches!(all_null.get(134), Some(Nullable::Null)));
            assert!(all_null.get(135).is_none());
            assert_eq!(all_null.iter_non_null().count(), 0);
        });

        // Multi-word (> 64 elems) nullable SQL array parity across get / iter / iter_non_null / nth
        let ok = Spi::get_one::<bool>(
            "SELECT borrow_get_i32(a, 0) IS NULL
                AND borrow_get_i32(a, 1) = 2
                AND borrow_get_i32(a, 64) = 65
                AND borrow_get_i32(a, 126) IS NULL
                AND borrow_get_i32(a, 127) = 128
                AND borrow_get_i32(a, 134) = 135
                AND borrow_get_i32(a, 135) IS NULL
                AND cardinality(borrow_arr_into_vec(a)) = 90
             FROM (
                SELECT array_agg(CASE WHEN i % 3 = 1 THEN NULL ELSE i END)::int4[] AS a
                FROM generate_series(1, 135) AS i
             ) s",
        )?;
        assert_eq!(ok, Some(true));

        // Verify ArrayIter::nth across nulls leaves subsequent next() aligned
        Spi::connect(|client| {
            let datum = client
                .select(
                    "SELECT array_agg(CASE WHEN i % 3 = 1 THEN NULL ELSE i END)::int4[] FROM generate_series(1, 135) AS i",
                    None,
                    &[],
                )?
                .first()
                .get_datum_by_ordinal(1)?
                .unwrap();
            let detoasted = unsafe { pg_sys::pg_detoast_datum_copy(datum.cast_mut_ptr()) };
            let flat: &FlatArray<'_, i32> = unsafe {
                <FlatArray<'_, i32> as pgrx::datum::BorrowDatum>::point_from(
                    core::ptr::NonNull::new(detoasted.cast()).unwrap(),
                )
                .as_ref()
            };
            let mut it = flat.iter();
            assert_eq!(it.len(), 135);
            assert!(matches!(it.nth(0), Some(Nullable::Null)));
            assert_eq!(it.next(), Some(Nullable::Valid(&2)));
            assert_eq!(it.nth(63), Some(Nullable::Valid(&66)));
            assert!(matches!(it.next(), Some(Nullable::Null)));
            assert_eq!(it.nth(66), Some(Nullable::Valid(&134)));
            assert_eq!(it.next(), Some(Nullable::Valid(&135)));
            assert_eq!(it.next(), None);
            unsafe { pg_sys::pfree(detoasted.cast()) };
            Ok::<(), pgrx::spi::Error>(())
        })?;
        Ok(())
    }

    // FIXME: lol SPI
    // #[pg_test]
    // fn borrow_test_f64_slice() -> Result<(), Box<dyn std::error::Error>> {
    //     let array = Spi::get_one::<&FlatArray<'_, f64>>("SELECT ARRAY[1.0, 2.0, 3.0]::float8[]")?
    //         .expect("datum was null");
    //     assert_eq!(array.as_slice()?, &[1.0, 2.0, 3.0]);
    //     Ok(())
    // }

    // #[pg_test]
    // fn borrow_test_f32_slice() -> Result<(), Box<dyn std::error::Error>> {
    //     let array = Spi::get_one::<&FlatArray<'_, f32>>("SELECT ARRAY[1.0, 2.0, 3.0]::float4[]")?
    //         .expect("datum was null");
    //     assert_eq!(array.as_slice()?, &[1.0, 2.0, 3.0]);
    //     Ok(())
    // }

    // #[pg_test]
    // fn borrow_test_i64_slice() -> Result<(), Box<dyn std::error::Error>> {
    //     let array = Spi::get_one::<&FlatArray<'_, i64>>("SELECT ARRAY[1, 2, 3]::bigint[]")?
    //         .expect("datum was null");
    //     assert_eq!(array.as_slice()?, &[1, 2, 3]);
    //     Ok(())
    // }

    // #[pg_test]
    // fn borrow_test_i32_slice() -> Result<(), Box<dyn std::error::Error>> {
    //     let array = Spi::get_one::<&FlatArray<'_, i32>>("SELECT ARRAY[1, 2, 3]::integer[]")?
    //         .expect("datum was null");
    //     assert_eq!(array.as_slice()?, &[1, 2, 3]);
    //     Ok(())
    // }

    // #[pg_test]
    // fn borrow_test_i16_slice() -> Result<(), Box<dyn std::error::Error>> {
    //     let array = Spi::get_one::<&FlatArray<'_, i16>>("SELECT ARRAY[1, 2, 3]::smallint[]")?
    //         .expect("datum was null");
    //     assert_eq!(array.as_slice()?, &[1, 2, 3]);
    //     Ok(())
    // }

    // #[pg_test]
    // fn borrow_test_slice_with_null() -> Result<(), Box<dyn std::error::Error>> {
    //     let array = Spi::get_one::<FlatArray<'_, i16>>("SELECT ARRAY[1, 2, 3, NULL]::smallint[]")?
    //         .expect("datum was null");
    //     assert_eq!(array.as_slice(), Err(FlatArraySliceError::ContainsNulls));
    //     Ok(())
    // }

    // #[pg_test]
    // fn borrow_test_array_of_points() -> Result<(), Box<dyn std::error::Error>> {
    //     let points: &FlatArray<'_, pg_sys::Point> = Spi::get_one(
    //         "SELECT ARRAY['(1,1)', '(2, 2)', '(3,3)', '(4,4)', NULL, '(5,5)']::point[]",
    //     )?
    //     .unwrap();
    //     let points = points.into_iter().collect::<Vec<_>>();
    //     let expected = vec![
    //         Some(pg_sys::Point { x: 1.0, y: 1.0 }),
    //         Some(pg_sys::Point { x: 2.0, y: 2.0 }),
    //         Some(pg_sys::Point { x: 3.0, y: 3.0 }),
    //         Some(pg_sys::Point { x: 4.0, y: 4.0 }),
    //         None,
    //         Some(pg_sys::Point { x: 5.0, y: 5.0 }),
    //     ];

    //     for (p, expected) in points.into_iter().zip(expected.into_iter()) {
    //         match (p, expected) {
    //             (Some(l), Some(r)) => {
    //                 assert_eq!(l.x, r.x);
    //                 assert_eq!(l.y, r.y);
    //             }
    //             (None, None) => (),
    //             _ => panic!("points not equal"),
    //         }
    //     }
    //     Ok(())
    // }

    // FIXME: needs to be type-subbed to a stringly type and SPI needs to make sense
    // #[pg_test]
    // fn borrow_test_text_array_as_vec_string() -> Result<(), Box<dyn std::error::Error>> {
    //     let a = Spi::get_one::<&FlatArray<'_, String>>(
    //         "SELECT ARRAY[NULL, NULL, NULL, NULL, 'the fifth element']::text[]",
    //     )?
    //     .expect("spi result was NULL")
    //     .into_iter()
    //     .collect::<Vec<_>>();
    //     assert_eq!(a, vec![None, None, None, None, Some(String::from("the fifth element"))]);
    //     Ok(())
    // }

    // FIXME: needs to be type-subbed to a stringly type
    // #[pg_test]
    // fn borrow_test_text_array_iter() -> Result<(), Box<dyn std::error::Error>> {
    //     let a = Spi::get_one::<&FlatArray<'_, String>>(
    //         "SELECT ARRAY[NULL, NULL, NULL, NULL, 'the fifth element']::text[]",
    //     )?
    //     .expect("spi result was NULL");

    //     let mut iter = a.iter();

    //     assert_eq!(iter.next(), Some(None));
    //     assert_eq!(iter.next(), Some(None));
    //     assert_eq!(iter.next(), Some(None));
    //     assert_eq!(iter.next(), Some(None));
    //     assert_eq!(iter.next(), Some(Some(String::from("the fifth element"))));
    //     assert_eq!(iter.next(), None);

    //     Ok(())
    // }

    // FIXME: Needs to be type-subbed to a stringly type
    // #[pg_test]
    // fn borrow_test_text_array_via_getter() -> Result<(), Box<dyn std::error::Error>> {
    //     let a = Spi::get_one::<&FlatArray<'_, String>>(
    //         "SELECT ARRAY[NULL, NULL, NULL, NULL, 'the fifth element']::text[]",
    //     )?
    //     .expect("spi result was NULL");

    //     assert_eq!(a.nth(0), Some(None));
    //     assert_eq!(a.nth(1), Some(None));
    //     assert_eq!(a.nth(2), Some(None));
    //     assert_eq!(a.nth(3), Some(None));
    //     assert_eq!(a.nth(4), Some(Some(String::from("the fifth element"))));
    //     assert_eq!(a.nth(5), None);

    //     Ok(())
    // }
}
