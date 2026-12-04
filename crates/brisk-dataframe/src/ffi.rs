// Copyright 2026 Brisk Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! C11 database and session handles. All exported operations contain Rust unwinds.
use std::cell::RefCell;
use std::ffi::c_char;
use std::ffi::c_int;
use std::ffi::CStr;
use std::ffi::CString;
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;

use brisk_io::arrow_ffi::catch_ffi_panic;

use crate::ArrowArray;
use crate::ArrowArrayStream;
use crate::ArrowSchema;
use crate::DataFrameError;
use crate::Database;
use crate::DatabaseOptions;
use crate::Session;
use crate::SessionOptions;

pub struct BriskDatabase(Arc<Database>);
pub struct BriskSession {
    session: Session,
    error: Mutex<Option<CString>>,
}

#[repr(C)]
pub struct BriskDbOptions {
    pub struct_size: usize,
    pub memory_limit_bytes: u64,
    pub num_threads: usize,
    pub scratch_dir: *const c_char,
    pub workspace_dsl: *const c_char,
    pub allow_local_paths: c_int,
}
#[repr(C)]
pub struct BriskSessionOptions {
    pub struct_size: usize,
    pub memory_limit_bytes: u64,
    pub num_threads: usize,
    pub read_only: c_int,
    pub tenant_id: *const c_char,
    pub tenant_weight: u32,
}
#[repr(C)]
pub struct BriskProgress {
    pub struct_size: u32,
    pub phase: u32,
    pub current_stage: u64,
    pub total_stages: u64,
    pub splits_done: u64,
    pub splits_total: u64,
    pub rows_scanned: u64,
    pub bytes_scanned: u64,
    pub spilled_bytes: u64,
}

thread_local! {static ERROR: RefCell<Option<CString>> = const {RefCell::new(None)};}
fn diagnostic(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).expect("NUL bytes replaced")
}
fn thread_error(value: Option<CString>) -> *const c_char {
    ERROR
        .try_with(|cell| {
            let mut slot = cell.borrow_mut();
            *slot = value;
            slot.as_ref().map_or(ptr::null(), |v| v.as_ptr())
        })
        .unwrap_or(ptr::null())
}
fn memory_limit(value: u64) -> exn::Result<Option<usize>, DataFrameError> {
    if value == 0 {
        return Ok(None);
    }
    Ok(Some(usize::try_from(value).map_err(|_| {
        DataFrameError::invalid_sql("Memory limit exceeds address space")
    })?))
}
/// # Safety
/// A non-null pointer must reference a valid NUL-terminated string for this call.
unsafe fn optional_text(pointer: *const c_char) -> exn::Result<Option<String>, DataFrameError> {
    if pointer.is_null() {
        return Ok(None);
    }
    // SAFETY: Guaranteed by caller for the duration of this conversion.
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .map_err(|_| DataFrameError::invalid_sql("Expected a UTF-8 string"))?;
    Ok(Some(text.to_owned()))
}
/// # Safety
/// A non-null options pointer must provide an initialized size_t followed by
/// at least that many initialized bytes of the corresponding C options layout.
unsafe fn options<'a, T>(pointer: *const T) -> exn::Result<Option<&'a T>, DataFrameError> {
    if pointer.is_null() {
        return Ok(None);
    }
    // SAFETY: Both C option layouts begin with an initialized size_t.
    if unsafe { pointer.cast::<usize>().read() } < std::mem::size_of::<T>() {
        exn::bail!(DataFrameError::invalid_sql(
            "Options struct_size is too small"
        ));
    }
    // SAFETY: The validated size covers T, and the caller supplies the matching layout.
    Ok(Some(unsafe { &*pointer }))
}
/// # Safety
/// out_error must be NULL or a writable pointer slot valid throughout the call.
unsafe fn open_handle<T>(
    out_error: *mut *const c_char,
    open: impl FnOnce() -> exn::Result<T, DataFrameError>,
) -> *mut T {
    let result = catch_ffi_panic(
        || open().map_err(|e| diagnostic(&e.to_string())),
        |e| Err(diagnostic(e)),
    );
    let (handle, message) = match result {
        Ok(handle) => (Box::into_raw(Box::new(handle)), None),
        Err(e) => (ptr::null_mut(), Some(e)),
    };
    let text = catch_ffi_panic(
        || thread_error(message),
        |_| c"Error reporting unavailable".as_ptr(),
    );
    if !out_error.is_null() {
        // SAFETY: The caller has supplied a writable output slot.
        unsafe { out_error.write(text) };
    }
    handle
}
fn run(
    handle: Option<&BriskSession>,
    op: impl FnOnce(&Session) -> exn::Result<(), DataFrameError>,
) -> c_int {
    let Some(handle) = handle else {
        return -1;
    };
    let error = catch_ffi_panic(
        || {
            op(&handle.session)
                .err()
                .map(|e| diagnostic(&e.to_string()))
        },
        |e| Some(diagnostic(e)),
    );
    let status = if error.is_some() { -1 } else { 0 };
    *handle.error.lock().unwrap_or_else(|e| e.into_inner()) = error;
    status
}

#[no_mangle]
pub extern "C" fn brisk_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// # Safety
/// Strings, options, and the optional error output must satisfy the layout in brisk.h.
#[no_mangle]
pub unsafe extern "C" fn brisk_db_open(
    uri_or_path: *const c_char,
    opts: *const BriskDbOptions,
    out_error: *mut *const c_char,
) -> *mut BriskDatabase {
    // SAFETY: The caller provides live inputs and a writable optional error slot.
    unsafe {
        open_handle(out_error, || {
            let mut config = DatabaseOptions::default();
            if let Some(opts) = options(opts)? {
                config.memory_limit_bytes = memory_limit(opts.memory_limit_bytes)?;
                config.num_threads = (opts.num_threads != 0).then_some(opts.num_threads);
                config.scratch_dir = optional_text(opts.scratch_dir)?.map(Into::into);
                config.workspace_dsl = optional_text(opts.workspace_dsl)?;
                config.allow_local_paths = opts.allow_local_paths != 0;
            }
            let uri = optional_text(uri_or_path)?.unwrap_or_default();
            Ok(BriskDatabase(Database::open(&uri, config)?))
        })
    }
}

/// # Safety
/// db must be null or an open handle being closed exactly once, outside concurrent calls.
#[no_mangle]
pub unsafe extern "C" fn brisk_db_close(db: *mut BriskDatabase) {
    if !db.is_null() {
        catch_ffi_panic(
            || {
                // SAFETY: The caller transfers this open box back to the library.
                drop(unsafe { Box::from_raw(db) });
            },
            |_| (),
        );
    }
}

/// # Safety
/// db must be null or a live handle. Options and output must satisfy brisk.h.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_open(
    db: *mut BriskDatabase,
    opts: *const BriskSessionOptions,
    out_error: *mut *const c_char,
) -> *mut BriskSession {
    // SAFETY: The caller provides live inputs and an optional writable error slot.
    unsafe {
        open_handle(out_error, || {
            let db = match db.as_ref() {
                Some(db) => db.0.clone(),
                None => Database::open(":memory:", Default::default())?,
            };
            let mut config = SessionOptions::default();
            if let Some(opts) = options(opts)? {
                config.memory_limit_bytes = memory_limit(opts.memory_limit_bytes)?;
                config.num_threads = (opts.num_threads != 0).then_some(opts.num_threads);
                config.read_only = opts.read_only != 0;
                config.tenant_id = optional_text(opts.tenant_id)?;
                config.tenant_weight = (opts.tenant_weight != 0).then_some(opts.tenant_weight);
            }
            Ok(BriskSession {
                session: db.session(config)?,
                error: Mutex::default(),
            })
        })
    }
}

/// # Safety
/// session must be null or an owned handle being closed once, outside concurrent calls.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_close(session: *mut BriskSession) {
    if !session.is_null() {
        catch_ffi_panic(
            || {
                // SAFETY: The caller transfers ownership of the boxed handle.
                drop(unsafe { Box::from_raw(session) });
            },
            |_| (),
        );
    }
}

/// # Safety
/// session must be null or valid. dsl must be null or a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_apply_workspace(
    session: *mut BriskSession,
    dsl: *const c_char,
) -> c_int {
    // SAFETY: The caller provides a valid session and a borrowed string or null.
    unsafe {
        run(session.as_ref(), |s| {
            s.apply_workspace_dsl(
                &optional_text(dsl)?
                    .ok_or_else(|| DataFrameError::invalid_sql("Missing workspace DSL"))?,
            )
        })
    }
}

/// # Safety
/// The caller transfers an initialized Arrow C Stream and borrows a valid handle and name.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_import_arrow_stream(
    session: *mut BriskSession,
    table_name: *const c_char,
    stream: *mut ArrowArrayStream,
) -> c_int {
    catch_ffi_panic(
        || {
            // SAFETY: A non-null stream points to a valid, owned Arrow stream descriptor.
            let input = unsafe { stream.as_mut() }.map(std::mem::take);
            // SAFETY: The name and session are valid for the call; stream ownership was
            // transferred.
            unsafe {
                run(session.as_ref(), |s| {
                    let input =
                        input.ok_or_else(|| DataFrameError::invalid_sql("Missing Arrow stream"))?;
                    let name = optional_text(table_name)?
                        .ok_or_else(|| DataFrameError::invalid_sql("Missing table name"))?;
                    s.import_arrow_stream(&name, input)
                })
            }
        },
        |_| -1,
    )
}

/// # Safety
/// All non-null pointers must conform to brisk.h and the Arrow C Data Interface.
/// The caller owns the parameter descriptors. out_stream is a writable output slot.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_query_arrow_stream(
    session: *mut BriskSession,
    sql: *const c_char,
    params_schema: *const ArrowSchema,
    params_row: *const ArrowArray,
    out_stream: *mut ArrowArrayStream,
) -> c_int {
    if !out_stream.is_null() {
        // SAFETY: The output slot may be uninitialized, so write without dropping its contents.
        unsafe { out_stream.write(ArrowArrayStream::empty()) };
    }
    // SAFETY: Optional descriptors are borrowed, with live Arrow buffers for this call only.
    unsafe {
        run(session.as_ref(), |s| {
            if out_stream.is_null() {
                exn::bail!(DataFrameError::invalid_sql("Missing Arrow output slot"));
            }
            let sql =
                optional_text(sql)?.ok_or_else(|| DataFrameError::invalid_sql("Missing SQL"))?;
            let (batch, tables) = match (params_schema.as_ref(), params_row.as_ref()) {
                (None, None) => (None, Vec::new()),
                (Some(schema), Some(row)) if row.length == 1 => {
                    let mut budget = None;
                    let (batch, tables) =
                        brisk_io::arrow_ffi::import_query_arguments(schema, row, |batch| {
                            budget.get_or_insert_with(|| s.query_binding_budget())(batch)
                        })
                        .map_err(DataFrameError::from_io)?;
                    (Some(batch), tables)
                }
                _ => exn::bail!(DataFrameError::invalid_sql(
                    "Parameters require a schema and a one-row Arrow struct"
                )),
            };
            let values = batch.as_ref().map(|b| b.get_row(0)).unwrap_or_default();
            let params = batch
                .iter()
                .flat_map(|b| &b.schema.fields)
                .map(|f| f.name.as_str())
                .zip(values)
                .collect::<Vec<_>>();
            let stream = s
                .query_with_tables(&sql, &params, tables)?
                .into_arrow_c_stream()?;
            out_stream.write(stream);
            Ok(())
        })
    }
}

/// # Safety
/// session must be null or a live handle. May run concurrently with query execution.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_cancel(session: *mut BriskSession) -> c_int {
    catch_ffi_panic(
        || {
            // SAFETY: The caller retains the session during this call.
            let Some(handle) = (unsafe { session.as_ref() }) else {
                return -1;
            };
            handle.session.cancel();
            0
        },
        |_| -1,
    )
}

/// # Safety
/// session must be null or live. out must point to an initialized BriskProgress
/// with struct_size set to sizeof(BriskProgress) or larger.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_progress(
    session: *const BriskSession,
    out: *mut BriskProgress,
) -> c_int {
    catch_ffi_panic(
        || {
            // SAFETY: Non-null pointers obey the size and lifetime contract above.
            unsafe {
                let Some(s) = session.as_ref() else {
                    return -1;
                };
                if out.is_null()
                    || (out.cast::<u32>().read() as usize) < std::mem::size_of::<BriskProgress>()
                {
                    return -1;
                }
                // Old C clients receive precisely their original progress prefix. A caller
                // requesting the extended snapshot also receives headroom for Arrow input.
                let supplied = (*out).struct_size as usize;
                let p = s.session.progress_with(u32::from);
                out.write(BriskProgress {
                    struct_size: std::mem::size_of::<BriskProgress>() as u32,
                    phase: p.phase,
                    current_stage: p.current_stage,
                    total_stages: p.total_stages,
                    splits_done: p.splits_done,
                    splits_total: p.splits_total,
                    rows_scanned: p.rows_scanned,
                    bytes_scanned: p.bytes_scanned,
                    spilled_bytes: p.spilled_bytes,
                });
                let extended = std::mem::size_of::<BriskProgress>() + std::mem::size_of::<u64>();
                if supplied >= extended {
                    out.add(1).cast::<u64>().write(
                        s.session
                            .remaining_table_bytes()
                            .map_or(u64::MAX, |v| v as u64),
                    );
                    (*out).struct_size = extended as u32;
                }
            }
            0
        },
        |_| -1,
    )
}

/// # Safety
/// session must be null or a live handle. The returned text is thread-local.
#[no_mangle]
pub unsafe extern "C" fn brisk_session_last_error(session: *const BriskSession) -> *const c_char {
    catch_ffi_panic(
        || {
            // SAFETY: The caller retains the session while obtaining the error snapshot.
            let Some(s) = (unsafe { session.as_ref() }) else {
                return ptr::null();
            };
            thread_error(s.error.lock().unwrap_or_else(|e| e.into_inner()).clone())
        },
        |_| ptr::null(),
    )
}

#[cfg(test)]
mod tests {

    #[test]
    fn arrow_stream_slots_have_defined_ownership_after_validation_errors() {
        let mut input = brisk_io::export_arrow_stream(brisk_ir::Schema::empty(), vec![]);
        // SAFETY: The stream is valid, and the null handle is handled by the API.
        assert_ne!(
            unsafe {
                brisk_session_import_arrow_stream(ptr::null_mut(), c"table".as_ptr(), &mut input)
            },
            0
        );
        assert!(input.is_released());

        let mut output = std::mem::MaybeUninit::uninit();
        // SAFETY: The output points to a writable slot, and the null handle is handled by the API.
        assert_ne!(
            unsafe {
                brisk_session_query_arrow_stream(
                    ptr::null_mut(),
                    c"SELECT 1".as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    output.as_mut_ptr(),
                )
            },
            0
        );
        // SAFETY: The API initializes the slot before returning an error.
        assert!(unsafe { output.assume_init() }.is_released());
    }

    use super::*;

    #[test]
    fn c_query_exports_empty_dynamic_pivot() {
        // SAFETY: Null options select the default in-memory session.
        let handle = unsafe { brisk_session_open(ptr::null_mut(), ptr::null(), ptr::null_mut()) };
        assert!(!handle.is_null());
        // SAFETY: The sandbox and all streams are live and each query writes into
        // an empty stream slot. Import consumes and releases its stream.
        unsafe {
            let schema = brisk_ir::Schema::new(vec![brisk_ir::Field::new(
                "n",
                brisk_ir::DataType::Int64,
                false,
            )]);
            let mut input = brisk_io::export_arrow_stream(schema, Vec::new());
            assert_eq!(
                brisk_session_import_arrow_stream(handle, c"records".as_ptr(), &mut input),
                0
            );
            for (sql, fields) in [
                (c"PIVOT records ON n USING COUNT(*)", 0),
                (c"SELECT * FROM records PIVOT(COUNT(*) FOR n IN (ANY))", 0),
            ] {
                let mut output = ArrowArrayStream::empty();
                let provided = brisk_session_query_arrow_stream(
                    handle,
                    sql.as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    &mut output,
                );
                if provided != 0 {
                    let err = CStr::from_ptr(brisk_session_last_error(handle));
                    panic!("{sql:?}: {err:?}");
                }
                let (schema, batches) = brisk_io::import_arrow_stream(&mut output).unwrap();
                assert_eq!(schema.len(), fields);
                assert!(batches.iter().all(|batch| batch.num_rows == 0));
            }
            brisk_session_close(handle);
        }
    }

    #[test]
    fn c_query_reports_a_panicking_table_source() {
        struct PanickingSource;

        impl brisk_io::TableSource for PanickingSource {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn name(&self) -> &str {
                "panicking"
            }
            fn schema(&self) -> &brisk_ir::Schema {
                panic!("schema discovery panic")
            }
            fn estimated_size_bytes(&self) -> Option<u64> {
                None
            }
            fn plan_morsels(
                &self,
                _: Option<&[usize]>,
                _: &[brisk_ir::Expr],
                _: usize,
            ) -> exn::Result<(Vec<brisk_io::IoMorsel>, brisk_io::ScanPlanStats), brisk_io::IoError>
            {
                unreachable!()
            }
            fn read_morsel(
                &self,
                _: &brisk_io::IoMorsel,
                _: usize,
            ) -> exn::Result<Vec<brisk_vector::RowVector>, brisk_io::IoError> {
                unreachable!()
            }
        }

        let mut ctx = crate::SessionContext::new();
        ctx.register_table("panicking", Arc::new(PanickingSource));
        let mut db = BriskDatabase(Database::from_context(ctx));
        let mut output = ArrowArrayStream::empty();
        // SAFETY: The handle is live and output is writable throughout the calls.
        unsafe {
            let handle = brisk_session_open(&mut db, ptr::null(), ptr::null_mut());
            assert_eq!(
                brisk_session_query_arrow_stream(
                    handle,
                    c"SELECT * FROM panicking".as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    &mut output
                ),
                -1
            );
            assert!(CStr::from_ptr(brisk_session_last_error(handle))
                .to_str()
                .unwrap()
                .contains("schema discovery panic"));
            assert!(output.is_released());
            assert_eq!((*handle).session.progress().phase, "failed");
            assert_eq!(
                brisk_session_query_arrow_stream(
                    handle,
                    c"SELECT 1".as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    &mut output
                ),
                0
            );
            drop(output);
            brisk_session_close(handle);
        }
    }

    #[test]
    fn imported_stream_stops_at_the_first_over_budget_batch() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use brisk_ir::DataType;
        use brisk_ir::Field;
        use brisk_ir::ScalarValue;
        use brisk_ir::Schema;
        use brisk_vector::RowVector;
        use brisk_vector::Vector;
        let schema = Schema::new(vec![Field::new("n", DataType::Int64, false)]);
        let values = (0..128).map(ScalarValue::Int64).collect::<Vec<_>>();
        let batch = RowVector::new(
            Arc::new(schema.clone()),
            vec![Arc::new(
                Vector::from_scalars(&DataType::Int64, &values).unwrap(),
            )],
        )
        .unwrap();
        let read = Arc::new(AtomicUsize::new(0));
        let counter = read.clone();
        let batches = (0..8).map(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(batch.clone())
        });
        let mut stream = brisk_io::arrow_ffi::export_arrow_stream_from_iter(schema, batches);
        let opts = BriskDbOptions {
            struct_size: std::mem::size_of::<BriskDbOptions>(),
            memory_limit_bytes: 64,
            num_threads: 1,
            scratch_dir: ptr::null(),
            workspace_dsl: ptr::null(),
            allow_local_paths: 0,
        };
        // SAFETY: All borrowed options and string literals remain live through the calls.
        // The import consumes the exported stream even when it rejects the first batch.
        unsafe {
            let db = brisk_db_open(ptr::null(), &opts, ptr::null_mut());
            let session = brisk_session_open(db, ptr::null(), ptr::null_mut());
            assert!(!session.is_null());
            assert_eq!(
                brisk_session_import_arrow_stream(session, c"data".as_ptr(), &mut stream),
                -1
            );
            assert!(stream.is_released());
            assert_eq!(read.load(Ordering::Relaxed), 1);
            assert!(CStr::from_ptr(brisk_session_last_error(session))
                .to_string_lossy()
                .contains("memory_limit_bytes"));
            brisk_session_close(session);
            brisk_db_close(db);
        }
    }

    #[test]
    fn c_open_diagnostics_and_borrowed_parameter_validation() {
        let mut error = ptr::null();
        let short = std::mem::size_of::<usize>();
        // SAFETY: The short prefix advertises exactly its size. All remaining
        // arguments are either NULL, borrowed exports, or writable stack slots.
        unsafe {
            let invalid = brisk_db_open(ptr::null(), (&raw const short).cast(), &mut error);
            assert!(invalid.is_null() && !error.is_null());
            let session = brisk_session_open(ptr::null_mut(), ptr::null(), &mut error);
            assert!(!session.is_null() && error.is_null());
            let mut out = ArrowArrayStream::empty();
            let row = ArrowArray::empty();
            let schema = ArrowSchema::empty();
            assert_eq!(
                brisk_session_query_arrow_stream(
                    session,
                    c"SELECT $n".as_ptr(),
                    &schema,
                    ptr::null(),
                    &mut out
                ),
                -1
            );
            assert!(out.is_released());
            assert_eq!(
                brisk_session_query_arrow_stream(
                    session,
                    c"SELECT $n".as_ptr(),
                    &schema,
                    &row,
                    &mut out
                ),
                -1
            );
            assert!(out.is_released());
            brisk_session_close(session);
        }
    }

    #[test]
    fn borrowed_parameters_require_named_scalar_fields_and_a_valid_struct_row() {
        let schema = Arc::new(brisk_ir::Schema::new(vec![brisk_ir::Field::new(
            "n",
            brisk_ir::DataType::Int64,
            true,
        )]));
        let column = brisk_vector::Vector::from_scalars(
            &brisk_ir::DataType::Int64,
            &[brisk_ir::ScalarValue::Int64(8)],
        )
        .unwrap();
        let batch = brisk_vector::RowVector::new(schema, vec![Arc::new(column)]).unwrap();
        let (schema, mut row) = brisk_io::arrow_ffi::export_arrow_batch(&batch).unwrap();
        let import = |row: &ArrowArray| {
            // SAFETY: The export owns its buffers for the duration of each borrowed import.
            unsafe { brisk_io::arrow_ffi::import_arrow_parameter_row(&schema, row) }
        };
        assert!(import(&row).is_ok());
        row.null_count = -1;
        assert!(import(&row).is_err());
        row.null_count = 0;
        let null_bit = 0u8;
        let bitmap = [(&raw const null_bit).cast::<std::ffi::c_void>()];
        let saved = row.buffers;
        row.buffers = bitmap.as_ptr().cast_mut();
        assert!(import(&row).is_err());
        row.buffers = saved;
        // SAFETY: Both exports have one live child; restore their descriptors before release.
        unsafe {
            let field = *schema.children;
            let column = *row.children;
            let name = (*field).name;
            for empty in [ptr::null(), c"".as_ptr()] {
                (*field).name = empty;
                assert!(import(&row).is_err());
            }
            (*field).name = name;
            (*column).dictionary = column;
            assert!(import(&row).is_err());
            (*column).dictionary = ptr::null_mut();
            for count in [-2, 2] {
                (*column).null_count = count;
                assert!(import(&row).is_err());
            }
            (*column).null_count = 0;
        }
        assert!(import(&row).is_ok());
    }

    #[test]
    fn c_header_declares_every_exported_symbol() {
        let ffi_src = include_str!("ffi.rs");
        let header = include_str!("../include/brisk.h");

        assert!(header.contains("#ifndef ARROW_C_DATA_INTERFACE"));
        assert!(header.contains("#ifndef ARROW_C_STREAM_INTERFACE"));
        assert!(header.contains("struct ArrowSchema"));
        assert!(header.contains("struct ArrowArray"));
        assert!(header.contains("struct ArrowArrayStream"));

        let mut exported = Vec::new();
        for line in ffi_src.lines() {
            if let Some(rest) = line.split("extern \"C\" fn ").nth(1) {
                if let Some(sym) = rest.split('(').next() {
                    let sym = sym.trim();
                    if sym.starts_with("brisk_") {
                        exported.push(sym);
                    }
                }
            }
        }
        assert_eq!(exported.len(), 11, "{exported:?}");
        for definition in [
            "#define BRISK_VERSION_MAJOR 0",
            "#define BRISK_VERSION_MINOR 1",
            "#define BRISK_VERSION_PATCH 0",
            "#define BRISK_VERSION_STRING \"0.1.0\"",
        ] {
            assert!(header.contains(definition), "{definition}");
        }
        for sym in exported {
            assert!(
                header.lines().any(|line| line.starts_with("BRISK_API ") && line.contains(&format!("{sym}("))),
                "crates/brisk-dataframe/include/brisk.h is missing C declaration for '{sym}'"
            );
        }
    }
}
