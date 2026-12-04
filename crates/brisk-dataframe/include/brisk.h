/*
 * Copyright 2026 Brisk Developers
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#ifndef BRISK_H
#define BRISK_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define BRISK_VERSION_MAJOR 0
#define BRISK_VERSION_MINOR 1
#define BRISK_VERSION_PATCH 0
#define BRISK_VERSION_STRING "0.1.0"

#ifndef BRISK_API
#if defined(_WIN32) && defined(BRISK_BUILD_SHARED)
#define BRISK_API __declspec(dllexport)
#elif defined(_WIN32) && defined(BRISK_USE_SHARED)
#define BRISK_API __declspec(dllimport)
#elif defined(__GNUC__) || defined(__clang__)
#define BRISK_API __attribute__((visibility("default")))
#else
#define BRISK_API
#endif
#endif

#ifndef ARROW_C_DATA_INTERFACE
#define ARROW_C_DATA_INTERFACE

#define ARROW_FLAG_DICTIONARY_ORDERED 1
#define ARROW_FLAG_NULLABLE 2
#define ARROW_FLAG_MAP_KEYS_SORTED 4

struct ArrowSchema {
  const char* format;
  const char* name;
  const char* metadata;
  int64_t flags;
  int64_t n_children;
  struct ArrowSchema** children;
  struct ArrowSchema* dictionary;

  void (*release)(struct ArrowSchema*);
  void* private_data;
};

struct ArrowArray {
  int64_t length;
  int64_t null_count;
  int64_t offset;
  int64_t n_buffers;
  int64_t n_children;
  const void** buffers;
  struct ArrowArray** children;
  struct ArrowArray* dictionary;

  void (*release)(struct ArrowArray*);
  void* private_data;
};

#endif /* ARROW_C_DATA_INTERFACE */

#ifndef ARROW_C_STREAM_INTERFACE
#define ARROW_C_STREAM_INTERFACE

struct ArrowArrayStream {
  int (*get_schema)(struct ArrowArrayStream*, struct ArrowSchema* out);
  int (*get_next)(struct ArrowArrayStream*, struct ArrowArray* out);
  const char* (*get_last_error)(struct ArrowArrayStream*);

  void (*release)(struct ArrowArrayStream*);
  void* private_data;
};

#endif /* ARROW_C_STREAM_INTERFACE */

typedef struct BriskDatabase BriskDatabase;
typedef struct BriskSession BriskSession;

/* Initialize struct_size to sizeof(the struct). Zero limits use database defaults. */
typedef struct BriskDbOptions {
  size_t struct_size;
  uint64_t memory_limit_bytes;
  size_t num_threads;
  const char *scratch_dir;
  const char *workspace_dsl;
  int allow_local_paths;
} BriskDbOptions;

typedef struct BriskSessionOptions {
  size_t struct_size;
  uint64_t memory_limit_bytes;
  size_t num_threads;
  int read_only;
  const char *tenant_id;
  uint32_t tenant_weight;
} BriskSessionOptions;

/* Phases: 0 idle, 1 planning, 2 running, 3 succeeded, 4 failed, 5 cancelled. */
typedef struct BriskProgress {
  uint32_t struct_size;
  uint32_t phase;
  uint64_t current_stage, total_stages, splits_done, splits_total;
  uint64_t rows_scanned, bytes_scanned, spilled_bytes;
} BriskProgress;

BRISK_API const char* brisk_version(void);
/* NULL options use defaults. When supplied, out_error receives NULL on success or a
 * thread-local diagnostic valid until the next open or error lookup on this thread. */
BRISK_API BriskDatabase* brisk_db_open(const char* uri_or_path, const BriskDbOptions* options, const char** out_error);
BRISK_API void brisk_db_close(BriskDatabase* db);
/* NULL db opens a private in-memory database. Child sessions and streams retain it. */
BRISK_API BriskSession* brisk_session_open(BriskDatabase* db, const BriskSessionOptions* options, const char** out_error);
BRISK_API void brisk_session_close(BriskSession* session);
BRISK_API int brisk_session_apply_workspace(BriskSession* session, const char* dsl_text);
/* Transfers ownership of stream on success and failure. */
BRISK_API int brisk_session_import_arrow_stream(BriskSession* session, const char* table_name, struct ArrowArrayStream* stream);
/* Parameters are borrowed for this call only. Supply both NULL or a one-row struct
 * with named scalar fields. Release out_stream after consuming it. */
BRISK_API int brisk_session_query_arrow_stream(BriskSession* session, const char* sql, const struct ArrowSchema* params_schema, const struct ArrowArray* params_row, struct ArrowArrayStream* out_stream);
/* These operations may run concurrently with query submission and Arrow get_next.
 * Close a handle only after all concurrent calls using it have finished. */
BRISK_API int brisk_session_cancel(BriskSession* session);
BRISK_API int brisk_session_progress(const BriskSession* session, BriskProgress* out_progress);
/* The returned diagnostic is valid until the next open or error lookup on this thread. */
BRISK_API const char* brisk_session_last_error(const BriskSession* session);

#ifdef __cplusplus
}
#endif

#endif /* BRISK_H */
