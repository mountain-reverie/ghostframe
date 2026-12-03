// SPDX-License-Identifier: MIT OR Apache-2.0
//! The `struct_size` rule, in one place.
//!
//! A struct that crosses the boundary starts with `uint32_t struct_size`. The
//! caller sets it to `sizeof` of the struct it was built against; the library
//! built against revision N accepts any caller size from revision 1's up to a
//! sanity bound ([`MAX_STRUCT_SIZE`]), and works on the common prefix:
//!
//! - **In-structs** (read by the library, e.g. `gf_client_config`):
//!   [`read_in`] copies `min(claimed, size_of::<T>())` bytes into a zeroed `T`,
//!   so a field an older caller does not have reads as its zero default. If the
//!   caller's struct is LARGER than this library's, the bytes past what the
//!   library knows must all be zero, otherwise a field the library would
//!   silently ignore is `GF_ERR_INVALID` (the rule of Linux's
//!   `copy_struct_from_user`).
//! - **Out-structs** (written by the library, `gf_event`, `gf_frame`):
//!   [`claimed_out_size`] validates, the caller fills a zeroed local, and
//!   [`write_out`] copies `min(claimed, size_of::<T>())` bytes out and sets
//!   `struct_size` to the number of bytes written. Never more than the caller
//!   promised, and the local being zeroed means no padding byte of the
//!   library's stack reaches the caller.
//!
//! The pointer is checked for null and alignment, and `struct_size` is read as
//! a single `u32` through it before any reference to the struct is formed.

use crate::types::gf_result;
use std::mem::{MaybeUninit, size_of};

/// The most a caller may claim for a struct. Revision 1's are all under 300
/// bytes; a claim past this is an uninitialised `struct_size` or a hostile one,
/// not a newer header, and is refused rather than read.
pub(crate) const MAX_STRUCT_SIZE: usize = 4096;

/// A struct whose every bit pattern is a valid value, so one built by copying
/// arbitrary caller bytes into zeroed memory is sound to use.
///
/// # Safety
/// Implement only for `#[repr(C)]` types made of integers, raw pointers and
/// arrays or structs of those, with no `bool`, enum, reference or niche.
pub(crate) unsafe trait Pod: Copy {}

/// Check `p` is usable and return the size the caller claims, which is at
/// least `min` and at most [`MAX_STRUCT_SIZE`]. The first field of `T` must be
/// the `u32` `struct_size`.
///
/// # Safety
/// `p` must be null or point to at least four readable bytes if it is aligned.
pub(crate) unsafe fn claimed_size<T>(p: *const T, min: usize) -> Result<usize, gf_result> {
    if p.is_null() || !p.is_aligned() {
        return Err(gf_result::GF_ERR_INVALID);
    }
    // SAFETY: non-null and aligned for `T`, whose first field is a `u32`
    // (alignment of `T` is at least that of `u32`); one `u32` is read, and no
    // reference to the struct is formed.
    let claimed = unsafe { p.cast::<u32>().read() } as usize;
    if claimed < min || claimed > MAX_STRUCT_SIZE {
        return Err(gf_result::GF_ERR_INVALID);
    }
    Ok(claimed)
}

/// [`claimed_size`] for an out-struct.
///
/// # Safety
/// As [`claimed_size`].
pub(crate) unsafe fn claimed_out_size<T>(p: *mut T, min: usize) -> Result<usize, gf_result> {
    // SAFETY: forwarded.
    unsafe { claimed_size(p.cast_const(), min) }
}

/// Copy the caller's in-struct into a `T`, per the module doc.
///
/// # Safety
/// `p` must be null or point to `claimed` readable bytes, where `claimed` is
/// the `struct_size` stored at its start (the caller's contract; a size it
/// overstates is its own undefined behaviour, as in any C API).
pub(crate) unsafe fn read_in<T: Pod>(p: *const T, min: usize) -> Result<T, gf_result> {
    // SAFETY: forwarded.
    let claimed = unsafe { claimed_size(p, min)? };
    let known = size_of::<T>();
    let src = p.cast::<u8>();
    if claimed > known {
        // SAFETY: the caller promised `claimed` readable bytes at `p`.
        let tail = unsafe { std::slice::from_raw_parts(src.add(known), claimed - known) };
        if tail.iter().any(|b| *b != 0) {
            return Err(gf_result::GF_ERR_INVALID);
        }
    }
    let mut out = MaybeUninit::<T>::zeroed();
    // SAFETY: both ranges are `min(claimed, known)` bytes, inside the caller's
    // promise and inside `out`, and do not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().cast::<u8>(), claimed.min(known))
    };
    // SAFETY: zeroed, then overwritten with bytes; `T: Pod` makes every bit
    // pattern valid.
    Ok(unsafe { out.assume_init() })
}

/// Copy the first `min(claimed, size_of::<T>())` bytes of `local` to `dst`,
/// with `struct_size` set to that number. `local` is the library's zeroed,
/// filled-in copy.
///
/// # Safety
/// `dst` must be valid for `claimed` writable bytes (the caller's promise,
/// already checked by [`claimed_out_size`]), and `local` initialised in full
/// (it is built from `MaybeUninit::zeroed()`).
pub(crate) unsafe fn write_out<T>(dst: *mut T, claimed: usize, local: &mut MaybeUninit<T>) {
    let n = claimed.min(size_of::<T>());
    // SAFETY: `T`'s first field is a `u32`; `local` is zeroed and owned here.
    unsafe { local.as_mut_ptr().cast::<u32>().write(n as u32) };
    // SAFETY: `n` bytes are inside both `local` and the caller's struct, which
    // are distinct allocations.
    unsafe { std::ptr::copy_nonoverlapping(local.as_ptr().cast::<u8>(), dst.cast::<u8>(), n) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A revision-2 struct whose revision-1 prefix is 8 bytes, so the prefix
    /// rule is exercised with `min < size_of`, which revision 1 of the real
    /// structs cannot do.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct V2 {
        struct_size: u32,
        a: u32,
        b: u32, // added in revision 2
        c: u32, // added in revision 2
    }
    // SAFETY: integers only.
    unsafe impl Pod for V2 {}
    const V1_SIZE: usize = 8;

    fn read(words: &[u32]) -> Result<V2, gf_result> {
        let mut buf = vec![0u32; words.len().max(4)];
        buf[..words.len()].copy_from_slice(words);
        // SAFETY: `buf` is at least `claimed` bytes when the claim is honest;
        // the dishonest-claim cases below pass a buffer padded to 4 words and
        // claim at most that.
        unsafe { read_in(buf.as_ptr().cast::<V2>(), V1_SIZE) }
    }

    #[test]
    fn an_older_caller_gets_the_missing_fields_as_zero() {
        // Claims revision 1 (8 bytes) but the buffer behind it is 0xAA past
        // that: the library must not read what the caller did not promise.
        let buf = [8u32, 7, 0xAAAA_AAAA, 0xAAAA_AAAA];
        // SAFETY: `buf` is 16 bytes and the claimed size (its first word) is 8,
        // so the 8 bytes `read_in` may read are inside it.
        let got = unsafe { read_in(buf.as_ptr().cast::<V2>(), V1_SIZE) }.expect("accepted");
        assert_eq!((got.a, got.b, got.c), (7, 0, 0));
    }

    #[test]
    fn the_current_size_is_read_in_full() {
        let got = read(&[16, 1, 2, 3]).expect("accepted");
        assert_eq!((got.a, got.b, got.c), (1, 2, 3));
    }

    #[test]
    fn a_newer_caller_is_accepted_when_the_unknown_tail_is_zero() {
        let got = read(&[24, 1, 2, 3, 0, 0]).expect("accepted");
        assert_eq!((got.a, got.b, got.c), (1, 2, 3));
    }

    #[test]
    fn a_newer_caller_is_refused_when_a_field_we_do_not_know_is_set() {
        assert_eq!(read(&[24, 1, 2, 3, 0, 5]), Err(gf_result::GF_ERR_INVALID));
    }

    #[test]
    fn sizes_out_of_range_are_refused() {
        for claim in [0u32, 4, 7, MAX_STRUCT_SIZE as u32 + 1, u32::MAX] {
            assert_eq!(
                read(&[claim, 1, 2, 3]),
                Err(gf_result::GF_ERR_INVALID),
                "{claim}"
            );
        }
    }

    #[test]
    fn null_and_misaligned_pointers_are_refused() {
        // SAFETY: neither pointer is dereferenced before the checks fail.
        unsafe {
            assert_eq!(
                read_in::<V2>(std::ptr::null(), V1_SIZE),
                Err(gf_result::GF_ERR_INVALID)
            );
            let buf = [0u64; 4];
            let odd = buf.as_ptr().cast::<u8>().add(1).cast::<V2>();
            assert_eq!(read_in::<V2>(odd, V1_SIZE), Err(gf_result::GF_ERR_INVALID));
        }
    }

    #[test]
    fn an_out_struct_gets_only_the_bytes_the_caller_promised() {
        // The caller built against revision 1 (8 bytes) in a buffer whose next
        // words hold a canary: revision 2's fields must not land on it.
        let mut buf = [8u32, 0, 0xCAFE_CAFE, 0xCAFE_CAFE];
        let mut local = MaybeUninit::<V2>::zeroed();
        // SAFETY: `local` is zeroed; fields set through the pointer.
        unsafe {
            std::ptr::addr_of_mut!((*local.as_mut_ptr()).a).write(7);
            std::ptr::addr_of_mut!((*local.as_mut_ptr()).b).write(8);
            std::ptr::addr_of_mut!((*local.as_mut_ptr()).c).write(9);
            let p = buf.as_mut_ptr().cast::<V2>();
            let claimed = claimed_out_size(p, V1_SIZE).expect("valid");
            write_out(p, claimed, &mut local);
        }
        assert_eq!(buf, [8, 7, 0xCAFE_CAFE, 0xCAFE_CAFE]);
    }

    #[test]
    fn an_out_struct_larger_than_ours_is_written_up_to_our_size_and_says_so() {
        let mut buf = [
            24u32,
            0xAAAA_AAAA,
            0xAAAA_AAAA,
            0xAAAA_AAAA,
            0xCAFE_CAFE,
            0xCAFE_CAFE,
        ];
        let mut local = MaybeUninit::<V2>::zeroed();
        // SAFETY: as above.
        unsafe {
            std::ptr::addr_of_mut!((*local.as_mut_ptr()).a).write(7);
            let p = buf.as_mut_ptr().cast::<V2>();
            let claimed = claimed_out_size(p, V1_SIZE).expect("valid");
            write_out(p, claimed, &mut local);
        }
        // struct_size now says what was written (16), the unknown tail is untouched,
        // and the library's padding-free zeroed fields reached the caller.
        assert_eq!(buf, [16, 7, 0, 0, 0xCAFE_CAFE, 0xCAFE_CAFE]);
    }
}
