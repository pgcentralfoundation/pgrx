//LICENSE Copyright 2023-2023 PgCentral Foundation, Inc. <contact@pgcentral.org>
//LICENSE
//LICENSE All rights reserved.
//LICENSE
//LICENSE Use of this source code is governed by the MIT license that can be found in the LICENSE file.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[allow(unused_imports)]
    use crate as pgrx_unit_tests;
    use pgrx::prelude::*;
    use pgrx::{PgList, pg_sys};

    fn int_list() -> PgList<i32> {
        // SAFETY: NIL is a valid empty list, and `lappend_int` returns a new list of integers.
        unsafe { PgList::from_pg(pg_sys::lappend_int(std::ptr::null_mut(), 1)) }
    }

    fn oid_list() -> PgList<pg_sys::Oid> {
        // SAFETY: NIL is a valid empty list, and `lappend_oid` returns a new list of oids.
        unsafe { PgList::from_pg(pg_sys::lappend_oid(std::ptr::null_mut(), pg_sys::BOOLOID)) }
    }

    #[pg_test]
    fn pglist_replace_in_bounds() {
        let mut ints = int_list();
        ints.replace_int(0, 2);
        assert_eq!(ints.get_int(0), Some(2));

        let mut oids = oid_list();
        oids.replace_oid(0, pg_sys::TEXTOID);
        assert_eq!(oids.get_oid(0), Some(pg_sys::TEXTOID));
    }

    #[pg_test(error = "index out of bounds: the len is 1 but the index is 1")]
    fn pglist_replace_int_out_of_bounds() {
        int_list().replace_int(1, 2);
    }

    #[pg_test(error = "index out of bounds: the len is 1 but the index is 1")]
    fn pglist_replace_oid_out_of_bounds() {
        oid_list().replace_oid(1, pg_sys::TEXTOID);
    }

    #[pg_test(error = "PgList does not contain ints")]
    fn pglist_replace_int_in_oid_list() {
        oid_list().replace_int(0, 2);
    }

    #[pg_test(error = "PgList does not contain oids")]
    fn pglist_replace_oid_in_int_list() {
        int_list().replace_oid(0, pg_sys::TEXTOID);
    }
}
