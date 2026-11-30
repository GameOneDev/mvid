//! [`MumbleApi`] backed by the function table Mumble registers via
//! `mumble_registerAPIFunctions`.
//!
//! The table is copied into a process-global (the pointer Mumble passes must
//! not be stored). Every call copies the table out of the lock first, so no
//! lock is held while a call blocks on Mumble's main thread.
//!
//! [`set_enabled`]`(false)` makes every subsequent call fail fast with
//! [`ApiError::ShuttingDown`]; `mumble_shutdown` uses it so the worker never
//! starts a (main-thread-blocking) API call while shutdown waits for it.

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::api::{ApiError, ChannelId, ConnectionId, MumbleApi, UserId};
use crate::ffi::{self, MumbleAPI_v_1_2_x};

static TABLE: RwLock<Option<MumbleAPI_v_1_2_x>> = RwLock::new(None);
static PLUGIN_ID: AtomicU32 = AtomicU32::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Store a copy of Mumble's API table.
///
/// # Safety
/// `api` must point to a valid `MumbleAPI_v_1_2_x` (it is only read here).
pub unsafe fn register_table(api: *const c_void) {
    if api.is_null() {
        return;
    }
    // SAFETY: caller guarantees `api` points to a valid struct of this type.
    let table = unsafe { *(api as *const MumbleAPI_v_1_2_x) };
    let mut g = TABLE.write().unwrap_or_else(|e| e.into_inner());
    *g = Some(table);
}

/// Record the plugin id Mumble assigned in `mumble_init`.
pub fn set_plugin_id(id: u32) {
    PLUGIN_ID.store(id, Ordering::SeqCst);
}

/// Allow (`true`) or refuse (`false`) API calls.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
}

/// Whether a table has been registered.
pub fn has_table() -> bool {
    TABLE.read().map(|g| g.is_some()).unwrap_or(false)
}

/// Zero-sized handle to the registered Mumble API.
#[derive(Clone, Copy, Debug, Default)]
pub struct FfiApi;

impl FfiApi {
    fn table(&self) -> Result<(MumbleAPI_v_1_2_x, u32), ApiError> {
        if !ENABLED.load(Ordering::SeqCst) {
            return Err(ApiError::ShuttingDown);
        }
        let g = TABLE.read().unwrap_or_else(|e| e.into_inner());
        let t = g.ok_or(ApiError::NotAvailable)?;
        Ok((t, PLUGIN_ID.load(Ordering::SeqCst)))
    }

    /// Take ownership of a Mumble-allocated C string: copy it, then free it.
    fn take_string(t: &MumbleAPI_v_1_2_x, id: u32, ptr: *const c_char) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: Mumble returned a NUL-terminated string it allocated.
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        if let Some(free) = t.freeMemory {
            // SAFETY: the pointer came from Mumble and is freed exactly once.
            let rc = unsafe { free(id, ptr as *const c_void) };
            if rc != ffi::MUMBLE_EC_OK {
                tracing::warn!(rc, "freeMemory failed");
            }
        }
        s
    }

    fn string_call(
        &self,
        f: impl FnOnce(&MumbleAPI_v_1_2_x, u32, *mut *const c_char) -> Option<ffi::mumble_error_t>,
    ) -> Result<String, ApiError> {
        let (t, id) = self.table()?;
        let mut out: *const c_char = std::ptr::null();
        let rc = f(&t, id, &mut out).ok_or(ApiError::NotAvailable)?;
        ApiError::check(rc)?;
        Ok(Self::take_string(&t, id, out))
    }
}

impl MumbleApi for FfiApi {
    fn active_server_connection(&self) -> Result<ConnectionId, ApiError> {
        let (t, id) = self.table()?;
        let f = t.getActiveServerConnection.ok_or(ApiError::NotAvailable)?;
        let mut conn: ffi::mumble_connection_t = -1;
        // SAFETY: valid function pointer from Mumble; out-pointer is valid.
        ApiError::check(unsafe { f(id, &mut conn) })?;
        Ok(conn)
    }

    fn is_connection_synchronized(&self, conn: ConnectionId) -> Result<bool, ApiError> {
        let (t, id) = self.table()?;
        let f = t.isConnectionSynchronized.ok_or(ApiError::NotAvailable)?;
        let mut synced = false;
        // SAFETY: as above.
        ApiError::check(unsafe { f(id, conn, &mut synced) })?;
        Ok(synced)
    }

    fn local_user_id(&self, conn: ConnectionId) -> Result<UserId, ApiError> {
        let (t, id) = self.table()?;
        let f = t.getLocalUserID.ok_or(ApiError::NotAvailable)?;
        let mut user: ffi::mumble_userid_t = 0;
        // SAFETY: as above.
        ApiError::check(unsafe { f(id, conn, &mut user) })?;
        Ok(user)
    }

    fn user_name(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError> {
        self.string_call(|t, id, out| {
            // SAFETY: valid function pointer; `out` is a valid out-pointer.
            t.getUserName.map(|f| unsafe { f(id, conn, user, out) })
        })
    }

    fn user_hash(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError> {
        self.string_call(|t, id, out| {
            // SAFETY: as above.
            t.getUserHash.map(|f| unsafe { f(id, conn, user, out) })
        })
    }

    fn server_hash(&self, conn: ConnectionId) -> Result<String, ApiError> {
        self.string_call(|t, id, out| {
            // SAFETY: as above.
            t.getServerHash.map(|f| unsafe { f(id, conn, out) })
        })
    }

    fn channel_of_user(&self, conn: ConnectionId, user: UserId) -> Result<ChannelId, ApiError> {
        let (t, id) = self.table()?;
        let f = t.getChannelOfUser.ok_or(ApiError::NotAvailable)?;
        let mut ch: ffi::mumble_channelid_t = -1;
        // SAFETY: as above.
        ApiError::check(unsafe { f(id, conn, user, &mut ch) })?;
        Ok(ch)
    }

    fn users_in_channel(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<Vec<UserId>, ApiError> {
        let (t, id) = self.table()?;
        let f = t.getUsersInChannel.ok_or(ApiError::NotAvailable)?;
        let mut list: *mut ffi::mumble_userid_t = std::ptr::null_mut();
        let mut count: usize = 0;
        // SAFETY: as above.
        ApiError::check(unsafe { f(id, conn, channel, &mut list, &mut count) })?;
        let users = if list.is_null() || count == 0 {
            Vec::new()
        } else {
            // SAFETY: Mumble allocated `count` user ids at `list`.
            unsafe { std::slice::from_raw_parts(list, count) }.to_vec()
        };
        if let (false, Some(free)) = (list.is_null(), t.freeMemory) {
            // SAFETY: Mumble-allocated array, freed exactly once.
            unsafe { free(id, list as *const c_void) };
        }
        Ok(users)
    }

    fn channel_name(&self, conn: ConnectionId, channel: ChannelId) -> Result<String, ApiError> {
        self.string_call(|t, id, out| {
            // SAFETY: as above.
            t.getChannelName
                .map(|f| unsafe { f(id, conn, channel, out) })
        })
    }

    fn channel_description(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<String, ApiError> {
        self.string_call(|t, id, out| {
            // SAFETY: as above.
            t.getChannelDescription
                .map(|f| unsafe { f(id, conn, channel, out) })
        })
    }

    fn send_data(
        &self,
        conn: ConnectionId,
        receivers: &[UserId],
        data: &[u8],
        data_id: &str,
    ) -> Result<(), ApiError> {
        if receivers.is_empty() {
            return Ok(());
        }
        let data_id = CString::new(data_id).map_err(|_| ApiError::InvalidArgument("data id"))?;
        let (t, id) = self.table()?;
        let f = t.sendData.ok_or(ApiError::NotAvailable)?;
        // SAFETY: all pointers are valid for the given lengths for the call.
        ApiError::check(unsafe {
            f(
                id,
                conn,
                receivers.as_ptr(),
                receivers.len(),
                data.as_ptr(),
                data.len(),
                data_id.as_ptr(),
            )
        })
    }

    fn log(&self, message: &str) -> Result<(), ApiError> {
        let msg = CString::new(message.replace('\0', ""))
            .map_err(|_| ApiError::InvalidArgument("log message"))?;
        let (t, id) = self.table()?;
        let f = t.log.ok_or(ApiError::NotAvailable)?;
        // SAFETY: valid NUL-terminated string for the duration of the call.
        ApiError::check(unsafe { f(id, msg.as_ptr()) })
    }
}

#[cfg(test)]
mod tests {
    //! Exercises [`FfiApi`] against a fake function table implemented in Rust
    //! with the exact C signatures. This is the only test that touches the
    //! process-global table.

    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Live allocations handed to the "plugin": address -> array length
    /// (`None` for C strings).
    static ALLOCS: Mutex<Option<HashMap<usize, Option<usize>>>> = Mutex::new(None);
    type SentCall = (Vec<u32>, Vec<u8>, String);
    static SENT: Mutex<Vec<SentCall>> = Mutex::new(Vec::new());

    fn track(addr: usize, len: Option<usize>) {
        ALLOCS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(addr, len);
    }

    unsafe extern "C" fn free_memory(_id: u32, p: *const c_void) -> ffi::mumble_error_t {
        let entry = ALLOCS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .remove(&(p as usize));
        match entry {
            // SAFETY: allocated below with CString::into_raw.
            Some(None) => drop(unsafe { CString::from_raw(p as *mut c_char) }),
            // SAFETY: allocated below as a leaked boxed slice of `len` u32s.
            Some(Some(len)) => drop(unsafe {
                Box::from_raw(std::ptr::slice_from_raw_parts_mut(p as *mut u32, len))
            }),
            None => return ffi::MUMBLE_EC_POINTER_NOT_FOUND,
        }
        ffi::MUMBLE_EC_OK
    }

    unsafe extern "C" fn get_user_name(
        _id: u32,
        conn: i32,
        user: u32,
        out: *mut *const c_char,
    ) -> ffi::mumble_error_t {
        if conn != 7 {
            return ffi::MUMBLE_EC_CONNECTION_NOT_FOUND;
        }
        if user == 99 {
            return ffi::MUMBLE_EC_API_REQUEST_TIMEOUT;
        }
        let s = CString::new(format!("user{user}")).unwrap().into_raw();
        track(s as usize, None);
        // SAFETY: valid out pointer from the caller.
        unsafe { *out = s };
        ffi::MUMBLE_EC_OK
    }

    unsafe extern "C" fn get_users_in_channel(
        _id: u32,
        _conn: i32,
        channel: i32,
        out: *mut *mut u32,
        count: *mut usize,
    ) -> ffi::mumble_error_t {
        let v: Box<[u32]> = vec![1, 2, channel as u32].into_boxed_slice();
        let len = v.len();
        let p = Box::into_raw(v) as *mut u32;
        track(p as usize, Some(len));
        // SAFETY: valid out pointers from the caller.
        unsafe {
            *out = p;
            *count = len;
        }
        ffi::MUMBLE_EC_OK
    }

    unsafe extern "C" fn send_data(
        _id: u32,
        _conn: i32,
        users: *const u32,
        n: usize,
        data: *const u8,
        len: usize,
        data_id: *const c_char,
    ) -> ffi::mumble_error_t {
        // SAFETY: the caller passes valid arrays and a C string.
        let (u, d, id) = unsafe {
            (
                std::slice::from_raw_parts(users, n).to_vec(),
                std::slice::from_raw_parts(data, len).to_vec(),
                CStr::from_ptr(data_id).to_string_lossy().into_owned(),
            )
        };
        SENT.lock().unwrap().push((u, d, id));
        ffi::MUMBLE_EC_OK
    }

    #[test]
    fn calls_through_table_and_frees_everything() {
        // SAFETY: an all-zero table is all `None` function pointers.
        let mut table: MumbleAPI_v_1_2_x = unsafe { std::mem::zeroed() };
        table.freeMemory = Some(free_memory);
        table.getUserName = Some(get_user_name);
        table.getUsersInChannel = Some(get_users_in_channel);
        table.sendData = Some(send_data);
        // SAFETY: pointer to a valid table.
        unsafe { register_table(&table as *const _ as *const c_void) };
        set_plugin_id(3);
        set_enabled(true);
        let api = FfiApi;

        assert_eq!(api.user_name(7, 4).unwrap(), "user4");
        assert_eq!(
            api.user_name(8, 4),
            Err(ApiError::Code(ffi::MUMBLE_EC_CONNECTION_NOT_FOUND))
        );
        assert!(api.user_name(7, 99).unwrap_err().is_retryable());
        assert_eq!(api.users_in_channel(7, 5).unwrap(), vec![1, 2, 5]);
        // Missing function pointer.
        assert_eq!(api.user_hash(7, 1), Err(ApiError::NotAvailable));
        api.send_data(7, &[2, 3], b"hi", "mvid/hello").unwrap();
        assert_eq!(
            SENT.lock().unwrap().pop(),
            Some((vec![2, 3], b"hi".to_vec(), "mvid/hello".to_string()))
        );
        // Everything Mumble allocated was freed exactly once.
        assert!(ALLOCS.lock().unwrap().as_ref().unwrap().is_empty());

        // Disabled (shutdown): fail fast without calling into the table.
        set_enabled(false);
        assert_eq!(api.user_name(7, 4), Err(ApiError::ShuttingDown));
        set_enabled(true);
    }
}
