//! The shared memory of the cache, from nginx.

use core::ffi::c_void;
use core::ptr;

use ngx::ffi::{
    NGX_ERROR, NGX_OK, ngx_conf_t, ngx_int_t, ngx_pagesize, ngx_shared_memory_add, ngx_shm_zone_t, ngx_shmtx_lock,
    ngx_shmtx_t, ngx_shmtx_unlock, ngx_slab_alloc, ngx_slab_pool_t, ngx_str_t,
};

use super::cache::{Cache, Lock};

/// nginx takes the lock from a worker that dies with it.
pub struct ZoneLock(*mut ngx_shmtx_t);

impl Lock for ZoneLock {
    fn lock(&self) {
        // SAFETY: of a zone, which is there as long as the worker.
        unsafe { ngx_shmtx_lock(self.0) }
    }

    fn unlock(&self) {
        // SAFETY: as above.
        unsafe { ngx_shmtx_unlock(self.0) }
    }
}

/// In the shared memory itself: where the part for the cache is.
#[repr(C)]
struct Place {
    base: *mut u8,
    len: usize,
}

/// # Safety
///
/// Only while nginx reads its configuration. `tag` tells our zone from those of
/// other modules.
pub unsafe fn add(cf: *mut ngx_conf_t, size: usize, tag: *mut c_void) -> *mut ngx_shm_zone_t {
    const NAME: &[u8] = b"recode_webp";
    unsafe {
        let mut name = ngx_str_t {
            len: NAME.len(),
            data: NAME.as_ptr().cast_mut(),
        };
        let zone = ngx_shared_memory_add(cf, &mut name, size, tag);
        if !zone.is_null() {
            (*zone).init = Some(init);
        }
        zone
    }
}

/// `before`: what this has put into the zone for the last configuration, if
/// that had one of the same size. The images in it are still good.
unsafe extern "C" fn init(zone: *mut ngx_shm_zone_t, before: *mut c_void) -> ngx_int_t {
    unsafe {
        let mut place = before.cast::<Place>();
        if place.is_null() {
            let slab = (*zone).shm.addr.cast::<ngx_slab_pool_t>();
            place = ngx_slab_alloc(slab, size_of::<Place>()).cast();
            // All pages that are left.
            let len = (*slab).pfree * ngx_pagesize;
            let base = ngx_slab_alloc(slab, len).cast::<u8>();
            if place.is_null() || base.is_null() {
                return NGX_ERROR as ngx_int_t;
            }
            ptr::write(place, Place { base, len });
        }
        (*zone).data = place.cast();
        NGX_OK as ngx_int_t
    }
}

/// # Safety
///
/// `zone` must be from [`add`], and nginx must have set it up.
pub unsafe fn cache(zone: *mut ngx_shm_zone_t) -> Option<Cache<ZoneLock>> {
    unsafe {
        let place = (*zone).data.cast::<Place>().as_ref()?;
        let slab = (*zone).shm.addr.cast::<ngx_slab_pool_t>();
        Cache::new(place.base, place.len, ZoneLock(&raw mut (*slab).mutex))
    }
}
