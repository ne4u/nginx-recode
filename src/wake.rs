//! How a thread tells nginx that something is done, and how nginx then goes on
//! with a request that waits for it.

use core::ptr;

use ngx::ffi::{
    ngx_close_connection, ngx_connection_t, ngx_cycle_t, ngx_event_t, ngx_get_connection, ngx_handle_read_event,
    ngx_http_request_t, ngx_http_run_posted_requests,
};

/// A counter in the kernel that the worker listens to.
pub struct Bell {
    connection: *mut ngx_connection_t,
}

impl Bell {
    /// `heard` runs on nginx's thread, some time after the function returned
    /// here was called on any other.
    ///
    /// # Safety
    ///
    /// For nginx's `init_process`.
    pub unsafe fn new(
        cycle: *mut ngx_cycle_t,
        heard: unsafe extern "C" fn(*mut ngx_event_t),
    ) -> Result<(Self, impl Fn() + Send + Sync + 'static), &'static str> {
        unsafe {
            let log = (*cycle).log;
            let fd = libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC);
            if fd < 0 {
                return Err("eventfd() failed");
            }
            let connection = ngx_get_connection(fd, log);
            if connection.is_null() {
                libc::close(fd);
                return Err("no connection is left");
            }
            (*connection).log = log;
            let read = (*connection).read;
            (*read).handler = Some(heard);
            (*read).log = log;
            if ngx_handle_read_event(read, 0) != 0 {
                ngx_close_connection(connection);
                return Err("cannot wait for events");
            }
            let ring = move || {
                let one = 1u64;
                // It can only fail when it was rung already.
                libc::write(fd, (&raw const one).cast(), size_of::<u64>());
            };
            Ok((Self { connection }, ring))
        }
    }

    /// Makes it ready to be heard again.
    ///
    /// # Safety
    ///
    /// First thing in `heard`, with its event.
    pub unsafe fn quiet(ev: *mut ngx_event_t) {
        unsafe {
            let connection = (*ev).data.cast::<ngx_connection_t>();
            let mut count = 0u64;
            libc::read((*connection).fd, (&raw mut count).cast(), size_of::<u64>());
        }
    }

    /// # Safety
    ///
    /// For nginx's `exit_process`. Threads that are left only write to it.
    pub unsafe fn close(self) {
        unsafe { ngx_close_connection(self.connection) };
    }
}

/// Makes nginx ask for output, as if the client could take more. The request
/// may be gone after that.
///
/// # Safety
///
/// Only from an event, not from inside a filter, and `r` must be a live request.
pub unsafe fn resume(r: *mut ngx_http_request_t) {
    unsafe {
        let connection = (*r).connection;
        // The one whose turn it is: `r`, or a part of it.
        let active = (*connection).data.cast::<ngx_http_request_t>();
        let active = if active.is_null() { r } else { active };
        if let Some(handler) = (*active).write_event_handler {
            handler(active);
        }
        ngx_http_run_posted_requests(connection);
    }
}

/// Those that are about to be resumed.
pub struct Line<T>(std::collections::VecDeque<*mut T>);

impl<T> Line<T> {
    pub const fn new() -> Self {
        Self(std::collections::VecDeque::new())
    }

    pub fn push(&mut self, who: *mut T) {
        self.0.push_back(who);
    }

    pub fn next(&mut self) -> Option<*mut T> {
        self.0.pop_front()
    }

    pub fn remove(&mut self, who: *mut T) {
        self.0.retain(|&w| !ptr::eq(w, who));
    }
}
