package git

/*
#cgo darwin LDFLAGS: -liconv
#include <git2.h>
#include <git2/sys/filter.h>
#include <git2/sys/errors.h>
#include <iconv.h>
#include <errno.h>
#ifdef __APPLE__
#include <pthread.h>
#endif
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include "utf8.h"

// Callback intent is scoped to a locked native call and its repository, not
// configuration. Other handles/threads and nested calls retain their intent.
typedef struct {
    const git_repository *repo;
} task_encoding_comparison_context;
static _Thread_local task_encoding_comparison_context task_encoding_context;
static task_encoding_comparison_context task_encoding_comparison_begin(const git_repository *repo) {
    task_encoding_comparison_context previous = task_encoding_context;
    task_encoding_context.repo = repo;
    return previous;
}
static void task_encoding_comparison_end(task_encoding_comparison_context previous) {
    task_encoding_context = previous;
}
static int task_encoding_comparing(const git_repository *repo) {
    return repo && task_encoding_context.repo == repo;
}

// Payloads belong to filter lists, streams own their buffers, and iconv
// descriptors belong to one call. Registration happens only at initialization.
typedef struct {
    char *encoding;
    char *path;
    int roundtrip, strict_clean;
} task_encoding_payload;

typedef struct {
    git_writestream parent;
    git_writestream *next;
    const task_encoding_payload *payload;
    char *input;
    size_t size, capacity;
    int clean, failed;
} task_encoding_stream;

static int task_encoding_error(const task_encoding_payload *p, const char *message) {
    git_error_set(GIT_ERROR_FILTER, "working-tree-encoding '%s' for '%s': %s",
                  p->encoding, p->path, message);
    return -1;
}

static int task_encoding_oom(void) {
    git_error_set_oom();
    return -1;
}

static int task_encoding_utf(const char *name, const char *suffix) {
    if (strncasecmp(name, "UTF", 3)) return 0;
    name += 3;
    if (*name == '-') name++;
    return !strcasecmp(name, suffix);
}

static int task_encoding_space(unsigned char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\v' || c == '\f';
}

// Match Git's first case-insensitive substring and delimiter checks, without
// conflating aliases: SHIFT-JIS and SHIFT_JIS are different config tokens.
static int task_encoding_roundtrip(const char *list, const char *name) {
    size_t n = strlen(name);
    for (const char *p = list; *p; p++) {
        if (!strncasecmp(p, name, n))
            return (p == list || p[-1] == ',' || task_encoding_space(p[-1])) &&
                   (!p[n] || p[n] == ',' || task_encoding_space(p[n]));
    }
    return 0;
}

static void task_encoding_cleanup(git_filter *self, void *payload) {
    task_encoding_payload *p = payload;
    if (!p) return;
    free(p->encoding);
    free(p->path);
    free(p);
}

static int task_encoding_payload_new_with_config(void **out, git_repository *repo,
                                                 git_config *config,
                                                 const char *path, const char *attribute) {
    git_config *owned_config = NULL;
    git_config_entry *setting = NULL;
    const char *roundtrip = "SHIFT-JIS";
    task_encoding_payload *p;
    int error = 0;
    *out = NULL;
    if (GIT_ATTR_IS_UNSPECIFIED(attribute)) return GIT_PASSTHROUGH;
    // Stable libgit2 collapses an empty assignment into boolean true. Reject
    // both representations consistently instead of guessing or bypassing a
    // requested conversion. Explicit UTF-8 and unspecified remain bypasses.
    if (!GIT_ATTR_HAS_VALUE(attribute) || !*attribute) {
        git_error_set(GIT_ERROR_FILTER,
            "working-tree-encoding for '%s': true/false and empty assignments are unsupported; "
            "use working-tree-encoding=UTF-8 or !working-tree-encoding to disable conversion", path);
        return -1;
    }
    if (task_encoding_utf(attribute, "8")) return GIT_PASSTHROUGH;
    p = calloc(1, sizeof(*p));
    if (!p) return task_encoding_oom();
    p->encoding = strdup(attribute);
    p->path = strdup(path ? path : "");
    if (!p->encoding || !p->path) {
        task_encoding_cleanup(NULL, p);
        return task_encoding_oom();
    }
    p->strict_clean = !task_encoding_comparing(repo);
    if (!config) {
        error = git_repository_config_snapshot(&owned_config, repo);
        config = owned_config;
    }
    if (!error) {
        error = git_config_get_entry(&setting, config, "core.checkroundtripencoding");
        if (error == GIT_ENOTFOUND) {
            git_error_clear();
            error = 0;
        } else if (!error && !setting->value) {
            git_error_set(GIT_ERROR_CONFIG, "core.checkRoundtripEncoding requires a value");
            error = -1;
        } else if (!error) {
            roundtrip = setting->value;
        }
    }
    if (!error) p->roundtrip = task_encoding_roundtrip(roundtrip, attribute);
    git_config_entry_free(setting);
    git_config_free(owned_config);
    if (error) { task_encoding_cleanup(NULL, p); return error; }
    *out = p;
    return 0;
}

static int task_encoding_payload_new(void **out, git_repository *repo,
                                     const char *path, const char *attribute) {
    return task_encoding_payload_new_with_config(out, repo, NULL, path, attribute);
}

static int task_encoding_check(git_filter *self, void **payload,
                               const git_filter_source *source, const char **attrs) {
    uint16_t mode = git_filter_source_filemode(source);
    if (mode && mode != GIT_FILEMODE_BLOB && mode != GIT_FILEMODE_BLOB_EXECUTABLE)
        return GIT_PASSTHROUGH;
    int error = task_encoding_payload_new(payload, git_filter_source_repo(source),
                                         git_filter_source_path(source), attrs[0]);
    if (!error && (git_filter_source_flags(source) & GIT_FILTER_ALLOW_UNSAFE))
        ((task_encoding_payload *)*payload)->strict_clean = 0;
    return error;
}

static int task_encoding_bom(const char *input, size_t size, int width) {
    if (width == 2)
        return size >= 2 && (!memcmp(input, "\xff\xfe", 2) || !memcmp(input, "\xfe\xff", 2));
    return size >= 4 && (!memcmp(input, "\xff\xfe\0\0", 4) || !memcmp(input, "\0\0\xfe\xff", 4));
}

static int task_encoding_validate_bom(const task_encoding_payload *p, const char *input, size_t size) {
    const char *enc = p->encoding;
    if (((task_encoding_utf(enc, "16LE") || task_encoding_utf(enc, "16BE")) && task_encoding_bom(input, size, 2)) ||
        ((task_encoding_utf(enc, "32LE") || task_encoding_utf(enc, "32BE")) && task_encoding_bom(input, size, 4)))
        return task_encoding_error(p, "BOM is prohibited");
    if ((task_encoding_utf(enc, "16") && !task_encoding_bom(input, size, 2)) ||
        (task_encoding_utf(enc, "32") && !task_encoding_bom(input, size, 4)))
        return task_encoding_error(p, "BOM is required");
    return 0;
}

static const char *task_encoding_fallback(const char *name) {
    if (task_encoding_utf(name, "8")) return "UTF-8";
    if (!strcasecmp(name, "latin-1")) return "ISO-8859-1";
    return name;
}

#ifdef __APPLE__
// macOS 14+ system libiconv guards iconv_open/iconv_close with a process-wide
// pthread_rwlock_t that can lose wakeups when waiting threads receive signals
// (including Go's SIGURG preemption and SIGCHLD). Serialize open/close with a
// mutex while keeping iconv() and iconvctl() outside the lock.
static pthread_mutex_t task_iconv_mutex = PTHREAD_MUTEX_INITIALIZER;

static iconv_t task_iconv_open(const char *tocode, const char *fromcode) {
    int lock_err = pthread_mutex_lock(&task_iconv_mutex);
    if (lock_err != 0) {
        errno = lock_err;
        return (iconv_t)-1;
    }
    iconv_t cd = iconv_open(tocode, fromcode);
    int saved_errno = errno;
    pthread_mutex_unlock(&task_iconv_mutex);
    errno = saved_errno;
    return cd;
}

static int task_iconv_close(iconv_t cd) {
    int lock_err = pthread_mutex_lock(&task_iconv_mutex);
    if (lock_err != 0) {
        errno = lock_err;
        return -1;
    }
    int result = iconv_close(cd);
    int saved_errno = errno;
    pthread_mutex_unlock(&task_iconv_mutex);
    errno = saved_errno;
    return result;
}
#else
static iconv_t task_iconv_open(const char *tocode, const char *fromcode) {
    return iconv_open(tocode, fromcode);
}

static int task_iconv_close(iconv_t cd) {
    return iconv_close(cd);
}
#endif

// Buffers allocated here are always freed here, never passed off as git_buf
// allocations. Use the public writestream ABI to deliver converted bytes.
static int task_encoding_convert(char **output, size_t *output_size,
                                  const task_encoding_payload *p, const char *input,
                                  size_t size, int clean) {
    const char *from = clean ? p->encoding : "UTF-8";
    const char *to = clean ? "UTF-8" : p->encoding;
    const char *bom = NULL;
    size_t prefix = 0, capacity, remaining = size, used;
    char *buffer, *in = (char *)input, *out;
    iconv_t converter;
    *output = NULL;
    *output_size = 0;
    // Git bypasses empty content even for an unknown encoding.
    if (!size) return 0;
    if (clean && task_encoding_validate_bom(p, input, size)) return -1;
    if (!clean && !task_encoding_valid_utf8(input, size))
        return task_encoding_error(p, "invalid UTF-8 input for conversion");
    if (task_encoding_utf(from, "16LE-BOM") || task_encoding_utf(from, "16BE-BOM"))
        from = "UTF-16";
    if (task_encoding_utf(to, "16LE-BOM")) {
        to = "UTF-16LE"; bom = "\xff\xfe"; prefix = 2;
    } else if (task_encoding_utf(to, "16BE-BOM")) {
        to = "UTF-16BE"; bom = "\xfe\xff"; prefix = 2;
    }
    converter = task_iconv_open(to, from);
    if (converter == (iconv_t)-1)
        converter = task_iconv_open(task_encoding_fallback(to), task_encoding_fallback(from));
    if (converter == (iconv_t)-1)
        return task_encoding_error(p, "host iconv does not support this conversion");
#ifdef __APPLE__
    // Apple's public iconv extension makes unmappable output an EILSEQ error
    // instead of silently substituting a replacement character.
    int invalid_is_error = 1;
    if (iconvctl(converter, ICONV_SET_ILSEQ_INVALID, &invalid_is_error)) {
        task_iconv_close(converter);
        return task_encoding_error(p, "cannot enable strict host iconv conversion");
    }
#endif
    if (size > SIZE_MAX - 32) { task_iconv_close(converter); return task_encoding_oom(); }
    capacity = size + 32;
    buffer = malloc(capacity);
    if (!buffer) { task_iconv_close(converter); return task_encoding_oom(); }
    if (prefix) memcpy(buffer, bom, prefix);
    used = prefix;
    for (;;) {
        size_t available = capacity - used;
        out = buffer + used;
        // macOS system libiconv and Linux libc both take char **. Like Git,
        // do not append an iconv reset sequence to stateful encodings.
        size_t count = iconv(converter, &in, &remaining, &out, &available);
        used = out - buffer;
        if (count != (size_t)-1) {
            if (count) {
                free(buffer); task_iconv_close(converter);
                return task_encoding_error(p, "non-reversible host iconv conversion");
            }
            break;
        }
        if (errno != E2BIG) {
            free(buffer); task_iconv_close(converter);
            return task_encoding_error(p, "invalid or unrepresentable input for conversion");
        }
        if (capacity > SIZE_MAX / 2) {
            free(buffer); task_iconv_close(converter); return task_encoding_oom();
        }
        capacity *= 2;
        char *grown = realloc(buffer, capacity);
        if (!grown) { free(buffer); task_iconv_close(converter); return task_encoding_oom(); }
        buffer = grown;
    }
    if (task_iconv_close(converter) != 0) {
        free(buffer);
        return task_encoding_error(p, "cannot close host iconv converter");
    }
    if (clean && !task_encoding_valid_utf8(buffer, used)) {
        free(buffer);
        return task_encoding_error(p, "invalid Unicode scalar in converted content");
    }
    if (clean && p->strict_clean && p->roundtrip) {
        char *reverse = NULL;
        size_t reverse_size = 0;
        int error = task_encoding_convert(&reverse, &reverse_size, p, buffer, used, 0);
        if (!error && (reverse_size != size || memcmp(reverse, input, size)))
            error = task_encoding_error(p, "roundtrip conversion is not byte-identical");
        free(reverse);
        if (error) { free(buffer); return error; }
    }
    *output = buffer;
    *output_size = used;
    return 0;
}

static int task_encoding_write(git_writestream *stream, const char *buffer, size_t len) {
    task_encoding_stream *s = (task_encoding_stream *)stream;
    if (s->failed) return -1;
    if (!len) return 0;
    if (len > SIZE_MAX - s->size) { s->failed = 1; return task_encoding_oom(); }
    size_t required = s->size + len;
    if (required > s->capacity) {
        size_t capacity = required <= SIZE_MAX / 2 ? required * 2 : required;
        char *grown = realloc(s->input, capacity);
        if (!grown) { s->failed = 1; return task_encoding_oom(); }
        s->input = grown;
        s->capacity = capacity;
    }
    memcpy(s->input + s->size, buffer, len);
    s->size += len;
    return 0;
}

static int task_encoding_close(git_writestream *stream) {
    task_encoding_stream *s = (task_encoding_stream *)stream;
    char *output = NULL;
    size_t size = 0;
    // libgit2 closes streams even after a failed write. Never forward a
    // successfully converted prefix of a buffer whose accumulation failed.
    if (s->failed) return -1;
    int error = task_encoding_convert(&output, &size, s->payload, s->input, s->size, s->clean);
    if (error && s->clean && !s->payload->strict_clean) {
        const git_error *failure = git_error_last();
        // Git comparison-only conversion retains the original bytes on a
        // conversion error. Never hide allocation or configuration failures.
        if (failure && failure->klass == GIT_ERROR_FILTER) {
            git_error_clear();
            error = s->size ? s->next->write(s->next, s->input, s->size) : 0;
        }
    } else if (!error && size) {
        error = s->next->write(s->next, output, size);
    }
    free(output);
    if (!error) error = s->next->close(s->next);
    return error;
}

static void task_encoding_stream_free(git_writestream *stream) {
    task_encoding_stream *s = (task_encoding_stream *)stream;
    free(s->input);
    free(s);
}

static int task_encoding_stream_new(git_writestream **out, git_filter *self,
                                    void **payload, const git_filter_source *source,
                                    git_writestream *next) {
    task_encoding_stream *s = calloc(1, sizeof(*s));
    if (!s) return task_encoding_oom();
    s->parent.write = task_encoding_write;
    s->parent.close = task_encoding_close;
    s->parent.free = task_encoding_stream_free;
    s->next = next;
    s->payload = *payload;
    s->clean = git_filter_source_mode(source) == GIT_FILTER_TO_ODB;
    *out = &s->parent;
    return 0;
}

static git_filter task_encoding_filter = {
    .version = GIT_FILTER_VERSION,
    .attributes = "working-tree-encoding",
    .check = task_encoding_check,
    .stream = task_encoding_stream_new,
    .cleanup = task_encoding_cleanup
};

static int task_encoding_register(void) {
    // Smudge: native CRLF, native ident, encoding; clean reverses this.
    return git_filter_register("tasktool-working-tree-encoding", &task_encoding_filter, 150);
}

static int task_encoding_prepare(void **payload, git_repository *repo,
                                 const char *path, int index_only) {
    const char *attribute = NULL;
    int error = git_attr_get(&attribute, repo, index_only ? GIT_ATTR_CHECK_INDEX_ONLY :
                             GIT_ATTR_CHECK_FILE_THEN_INDEX, path, "working-tree-encoding");
    if (error) return error;
    return task_encoding_payload_new(payload, repo, path, attribute);
}

static int task_encoding_validate_payload(const task_encoding_payload *payload,
                                          const char *input, size_t size, int clean) {
    char *output = NULL;
    size_t output_size = 0;
    int error = task_encoding_convert(&output, &output_size, payload, input, size, clean);
    if (error && clean && !payload->strict_clean) {
        const git_error *failure = git_error_last();
        if (failure && failure->klass == GIT_ERROR_FILTER) {
            git_error_clear();
            error = 0;
        }
    }
    free(output);
    return error;
}

static int task_encoding_validate(git_repository *repo, const char *path,
                                  const char *input, size_t size, int clean, int index_only) {
    void *payload = NULL;
    int error = task_encoding_prepare(&payload, repo, path, index_only);
    if (error == GIT_PASSTHROUGH) return 0;
    if (!error) error = task_encoding_validate_payload(payload, input, size, clean);
    task_encoding_cleanup(NULL, payload);
    return error;
}

static int task_encoding_validate_blob_attr(git_repository *repo, git_config *config,
                                            const char *path, const git_oid *id,
                                            const char *attribute, int clean,
                                            const char **failed_op) {
    void *payload = NULL;
    git_blob *blob = NULL;
    int error = task_encoding_payload_new_with_config(&payload, repo, config, path, attribute);
    if (error == GIT_PASSTHROUGH) return 0;
    if (error) {
        *failed_op = "preflight working-tree-encoding";
        return error;
    }
    error = git_blob_lookup(&blob, repo, id);
    if (error) {
        *failed_op = "read encoding content";
        task_encoding_cleanup(NULL, payload);
        return error;
    }
    git_object_size_t raw_size = git_blob_rawsize(blob);
    if (raw_size > (git_object_size_t)SIZE_MAX) {
        git_error_set_oom();
        *failed_op = "preflight working-tree-encoding";
        git_blob_free(blob);
        task_encoding_cleanup(NULL, payload);
        return -1;
    }
    error = task_encoding_validate_payload(payload,
        (const char *)git_blob_rawcontent(blob), (size_t)raw_size, clean);
    if (error) *failed_op = "preflight working-tree-encoding";
    git_blob_free(blob);
    task_encoding_cleanup(NULL, payload);
    return error;
}

static int task_encoding_validate_blob(git_repository *repo, const char *path,
                                       const git_oid *id, int clean, int index_only,
                                       const char **failed_op) {
    const char *attribute = NULL;
    int error = git_attr_get(&attribute, repo, index_only ? GIT_ATTR_CHECK_INDEX_ONLY :
                             GIT_ATTR_CHECK_FILE_THEN_INDEX, path, "working-tree-encoding");
    if (error) {
        *failed_op = "preflight working-tree-encoding";
        return error;
    }
    return task_encoding_validate_blob_attr(repo, NULL, path, id, attribute, clean, failed_op);
}

enum {
    TASK_PREFLIGHT_OK = 0,
    TASK_PREFLIGHT_ERR_NATIVE = 1,
    TASK_PREFLIGHT_ERR_INVALID_PATH = 2,
    TASK_PREFLIGHT_ERR_UNSAFE_PATH = 3,
    TASK_PREFLIGHT_ERR_EXTERNAL_FILTER = 4,
    TASK_PREFLIGHT_ERR_CONFIG = 5
};

typedef struct {
    int kind;
    int native_code;
    const char *failed_op;
    const char *filter_key;
    char *path;
    char *driver;
    char *config_key;
} task_preflight_result;

static void task_preflight_result_free(task_preflight_result *r) {
    if (!r) return;
    free(r->path);
    free(r->driver);
    free(r->config_key);
    r->path = NULL;
    r->driver = NULL;
    r->config_key = NULL;
}

// Mirrors Go literalPath() for NUL-terminated index entry paths:
// 0 = valid, 1 = invalid ("expected a literal..."), 2 = unsafe ("unsafe...").
static int task_preflight_check_literal_path(const char *path) {
    if (!path || path[0] == '\0' || path[0] == '/') {
        return 1;
    }
    const char *p = path;
    for (;;) {
        const char *slash = strchr(p, '/');
        size_t len = slash ? (size_t)(slash - p) : strlen(p);
        if (len == 0) {
            return 2;
        }
        if (len == 1 && p[0] == '.') {
            return 2;
        }
        if (len == 2 && p[0] == '.' && p[1] == '.') {
            return 2;
        }
        if (len == 4 &&
            p[0] == '.' &&
            (p[1] == 'g' || p[1] == 'G') &&
            (p[2] == 'i' || p[2] == 'I') &&
            (p[3] == 't' || p[3] == 'T')) {
            return 2;
        }
        if (!slash) {
            break;
        }
        p = slash + 1;
    }
    return 0;
}

static int task_check_external_filter(task_preflight_result *out,
                                      git_repository *repo,
                                      git_config **config,
                                      const char *path,
                                      const char *driver,
                                      const char *const *filter_keys,
                                      int key_count) {
    if (!*config) {
        int error = git_repository_config_snapshot(config, repo);
        if (error) {
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = error;
            out->failed_op = "read operation configuration";
            return -1;
        }
    }
    size_t driver_len = strlen(driver);
    for (int k = 0; k < key_count; k++) {
        const char *key = filter_keys[k];
        size_t key_len = strlen(key);
        if (driver_len > SIZE_MAX - 9 - key_len) {
            git_error_set_oom();
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = -1;
            out->failed_op = "read filter configuration";
            return -1;
        }
        size_t cfg_len = 7 + driver_len + 1 + key_len + 1;
        char stack_key[128];
        char *heap_key = NULL;
        char *cfg_key = stack_key;
        if (cfg_len > sizeof(stack_key)) {
            heap_key = malloc(cfg_len);
            if (!heap_key) {
                git_error_set_oom();
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = -1;
                out->failed_op = "read filter configuration";
                return -1;
            }
            cfg_key = heap_key;
        }
        memcpy(cfg_key, "filter.", 7);
        memcpy(cfg_key + 7, driver, driver_len);
        cfg_key[7 + driver_len] = '.';
        memcpy(cfg_key + 7 + driver_len + 1, key, key_len + 1);

        const char *command = NULL;
        int cfg_err = git_config_get_string(&command, *config, cfg_key);
        if (cfg_err == GIT_ENOTFOUND) {
            git_error_clear();
            free(heap_key);
            continue;
        }
        if (cfg_err < 0) {
            out->config_key = heap_key ? heap_key : strdup(cfg_key);
            if (!out->config_key) {
                git_error_set_oom();
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = -1;
                out->failed_op = "read filter configuration";
            } else {
                out->kind = TASK_PREFLIGHT_ERR_CONFIG;
                out->native_code = cfg_err;
            }
            return -1;
        }
        free(heap_key);
        if (command && command[0] != '\0') {
            out->path = strdup(path);
            out->driver = strdup(driver);
            if (!out->path || !out->driver) {
                git_error_set_oom();
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = -1;
                out->failed_op = "preflight external filter";
            } else {
                out->kind = TASK_PREFLIGHT_ERR_EXTERNAL_FILTER;
                out->filter_key = key;
            }
            return -1;
        }
    }
    return 0;
}

// Single-crossing preflight over the already-populated in-memory index:
// validates literal paths, external smudge/process filter drivers, and
// working-tree-encoding blobs in one pass without per-entry cgo crossings.
static void task_preflight_index(task_preflight_result *out, git_repository *repo) {
    git_index *index = NULL;
    git_config *config = NULL;
    memset(out, 0, sizeof(*out));

    int error = git_attr_cache_flush(repo);
    if (error) {
        out->kind = TASK_PREFLIGHT_ERR_NATIVE;
        out->native_code = error;
        out->failed_op = "refresh attributes";
        goto cleanup;
    }

    error = git_repository_index(&index, repo);
    if (error) {
        out->kind = TASK_PREFLIGHT_ERR_NATIVE;
        out->native_code = error;
        out->failed_op = "read planned worktree index";
        goto cleanup;
    }

    const char *attr_names[2] = {"filter", "working-tree-encoding"};
    static const char *const filter_keys[2] = {"smudge", "process"};
    size_t count = git_index_entrycount(index);

    for (size_t i = 0; i < count; i++) {
        const git_index_entry *entry = git_index_get_byindex(index, i);
        if (!entry) continue;
        if (git_index_entry_stage(entry) != 0) continue;
        if (entry->mode != GIT_FILEMODE_BLOB && entry->mode != GIT_FILEMODE_BLOB_EXECUTABLE) {
            continue;
        }

        int path_status = task_preflight_check_literal_path(entry->path);
        if (path_status != 0) {
            out->path = strdup(entry->path ? entry->path : "");
            if (!out->path) {
                git_error_set_oom();
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = -1;
                out->failed_op = "validate worktree path";
            } else {
                out->kind = path_status == 1 ? TASK_PREFLIGHT_ERR_INVALID_PATH
                                             : TASK_PREFLIGHT_ERR_UNSAFE_PATH;
            }
            goto cleanup;
        }

        const char *values[2] = {NULL, NULL};
        error = git_attr_get_many(values, repo, GIT_ATTR_CHECK_INDEX_ONLY,
                                  entry->path, 2, attr_names);
        if (error) {
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = error;
            out->failed_op = "read worktree attributes";
            goto cleanup;
        }

        if (git_attr_value(values[0]) == GIT_ATTR_VALUE_STRING && values[0][0] != '\0') {
            if (task_check_external_filter(out, repo, &config, entry->path,
                                           values[0], filter_keys, 2) < 0) {
                goto cleanup;
            }
        }

        if (!GIT_ATTR_IS_UNSPECIFIED(values[1])) {
            if (!config && GIT_ATTR_HAS_VALUE(values[1]) && values[1][0] != '\0' &&
                !task_encoding_utf(values[1], "8")) {
                error = git_repository_config_snapshot(&config, repo);
                if (error) {
                    out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                    out->native_code = error;
                    out->failed_op = "preflight working-tree-encoding";
                    goto cleanup;
                }
            }
            const char *failed_op = NULL;
            error = task_encoding_validate_blob_attr(repo, config, entry->path,
                                                     &entry->id, values[1], 0, &failed_op);
            if (error) {
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = error;
                out->failed_op = failed_op ? failed_op : "preflight working-tree-encoding";
                goto cleanup;
            }
        }
    }

cleanup:
    git_config_free(config);
    git_index_free(index);
}

enum {
    TASK_CLEAN_MODE_VALIDATE = 0,
    TASK_CLEAN_MODE_HASH = 1,
    TASK_CLEAN_MODE_WRITE = 2
};

typedef struct {
    size_t path_offset;
    size_t data_offset;
    size_t data_len;
} task_clean_entry;

// Single-crossing clean-filter batch over packed paths and data:
// flushes attributes once, validates literal paths, rejects external
// clean/process drivers and invalid working-tree-encoding, runs native clean
// filters, and either validates, hashes, or atomically writes ODB blobs (only
// after all entries pass validation and cleaning).
static void task_clean_worktree_batch(task_preflight_result *out,
                                      git_repository *repo,
                                      const task_clean_entry *entries,
                                      size_t count,
                                      const char *paths_buf,
                                      size_t paths_len,
                                      const char *data_buf,
                                      size_t data_len,
                                      int mode,
                                      git_oid *out_oids) {
    git_config *config = NULL;
    git_buf *cleaned = NULL;
    uint8_t *used_filter = NULL;
    memset(out, 0, sizeof(*out));

    if (count == 0) {
        return;
    }
    if (!entries || !paths_buf || paths_len == 0 || paths_buf[paths_len - 1] != '\0' ||
        (mode != TASK_CLEAN_MODE_VALIDATE && mode != TASK_CLEAN_MODE_HASH && mode != TASK_CLEAN_MODE_WRITE) ||
        (mode != TASK_CLEAN_MODE_VALIDATE && !out_oids)) {
        git_error_set(GIT_ERROR_INVALID, "invalid worktree clean batch arguments");
        out->kind = TASK_PREFLIGHT_ERR_NATIVE;
        out->native_code = -1;
        out->failed_op = "validate worktree batch";
        return;
    }

    int error = git_attr_cache_flush(repo);
    if (error) {
        out->kind = TASK_PREFLIGHT_ERR_NATIVE;
        out->native_code = error;
        out->failed_op = "refresh attributes";
        goto cleanup;
    }

    if (mode == TASK_CLEAN_MODE_WRITE) {
        if (count > SIZE_MAX / sizeof(git_buf)) {
            git_error_set_oom();
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = -1;
            out->failed_op = "write worktree blobs";
            goto cleanup;
        }
        cleaned = calloc(count, sizeof(git_buf));
        used_filter = calloc(count, sizeof(uint8_t));
        if (!cleaned || !used_filter) {
            git_error_set_oom();
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = -1;
            out->failed_op = "write worktree blobs";
            goto cleanup;
        }
    }

    const char *attr_names[2] = {"filter", "working-tree-encoding"};
    static const char *const clean_keys[2] = {"clean", "process"};

    for (size_t i = 0; i < count; i++) {
        size_t path_off = entries[i].path_offset;
        size_t data_off = entries[i].data_offset;
        size_t len = entries[i].data_len;
        if (path_off >= paths_len || data_off > data_len || len > data_len - data_off || (len > 0 && !data_buf)) {
            git_error_set(GIT_ERROR_INVALID, "worktree clean batch entry out of bounds");
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = -1;
            out->failed_op = "validate worktree batch";
            goto cleanup;
        }
        const char *path = paths_buf + path_off;
        const char *input = len > 0 ? data_buf + data_off : "";

        int path_status = task_preflight_check_literal_path(path);
        if (path_status != 0) {
            out->path = strdup(path);
            if (!out->path) {
                git_error_set_oom();
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = -1;
                out->failed_op = "validate worktree path";
            } else {
                out->kind = path_status == 1 ? TASK_PREFLIGHT_ERR_INVALID_PATH
                                             : TASK_PREFLIGHT_ERR_UNSAFE_PATH;
            }
            goto cleanup;
        }

        const char *values[2] = {NULL, NULL};
        error = git_attr_get_many(values, repo, GIT_ATTR_CHECK_FILE_THEN_INDEX,
                                  path, 2, attr_names);
        if (error) {
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = error;
            out->failed_op = "read worktree attributes";
            goto cleanup;
        }

        if (git_attr_value(values[0]) == GIT_ATTR_VALUE_STRING && values[0][0] != '\0') {
            if (task_check_external_filter(out, repo, &config, path,
                                           values[0], clean_keys, 2) < 0) {
                goto cleanup;
            }
        }

        if (!GIT_ATTR_IS_UNSPECIFIED(values[1])) {
            if (!config && GIT_ATTR_HAS_VALUE(values[1]) && values[1][0] != '\0' &&
                !task_encoding_utf(values[1], "8")) {
                error = git_repository_config_snapshot(&config, repo);
                if (error) {
                    out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                    out->native_code = error;
                    out->failed_op = "preflight working-tree-encoding";
                    goto cleanup;
                }
            }
            void *payload = NULL;
            error = task_encoding_payload_new_with_config(&payload, repo, config, path, values[1]);
            if (error == GIT_PASSTHROUGH) {
                error = 0;
            } else if (!error) {
                error = task_encoding_validate_payload(payload, input, len, 1);
                task_encoding_cleanup(NULL, payload);
            }
            if (error) {
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = error;
                out->failed_op = "preflight working-tree-encoding";
                goto cleanup;
            }
        }

        git_filter_list *filters = NULL;
        error = git_filter_list_load(&filters, repo, NULL, path, GIT_FILTER_TO_ODB, 0);
        if (error) {
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = error;
            out->failed_op = "load clean filters";
            goto cleanup;
        }

        if (filters == NULL) {
            if (mode == TASK_CLEAN_MODE_HASH) {
                error = git_odb_hash(&out_oids[i], input, len, GIT_OBJECT_BLOB);
                if (error) {
                    out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                    out->native_code = error;
                    out->failed_op = "hash cleaned blob";
                    goto cleanup;
                }
            }
            continue;
        }

        git_buf local_buf = GIT_BUF_INIT;
        git_buf *target = (mode == TASK_CLEAN_MODE_WRITE) ? &cleaned[i] : &local_buf;
        error = git_filter_list_apply_to_buffer(target, filters, input, len);
        git_filter_list_free(filters);
        if (error) {
            if (mode != TASK_CLEAN_MODE_WRITE) {
                git_buf_dispose(&local_buf);
            }
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = error;
            out->failed_op = "clean selected content";
            goto cleanup;
        }

        if (mode == TASK_CLEAN_MODE_VALIDATE) {
            git_buf_dispose(&local_buf);
        } else if (mode == TASK_CLEAN_MODE_HASH) {
            error = git_odb_hash(&out_oids[i], local_buf.ptr ? local_buf.ptr : "",
                                 local_buf.size, GIT_OBJECT_BLOB);
            git_buf_dispose(&local_buf);
            if (error) {
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = error;
                out->failed_op = "hash cleaned blob";
                goto cleanup;
            }
        } else {
            used_filter[i] = 1;
        }
    }

    if (mode == TASK_CLEAN_MODE_WRITE) {
        for (size_t i = 0; i < count; i++) {
            const void *blob_ptr;
            size_t blob_len;
            if (used_filter[i]) {
                blob_ptr = cleaned[i].ptr ? cleaned[i].ptr : "";
                blob_len = cleaned[i].size;
            } else {
                size_t len = entries[i].data_len;
                blob_ptr = len > 0 ? (data_buf + entries[i].data_offset) : "";
                blob_len = len;
            }
            error = git_blob_create_from_buffer(&out_oids[i], repo, blob_ptr, blob_len);
            if (error) {
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = error;
                out->failed_op = "write cleaned blob";
                goto cleanup;
            }
        }
    }

cleanup:
    if (cleaned) {
        for (size_t i = 0; i < count; i++) {
            git_buf_dispose(&cleaned[i]);
        }
        free(cleaned);
    }
    free(used_filter);
    git_config_free(config);
}

enum {
    TASK_WORKTREE_ATTR_NONE = 0,
    TASK_WORKTREE_ATTR_ENCODING = 1 << 0,
    TASK_WORKTREE_ATTR_FILTER = 1 << 1
};

typedef struct {
    size_t index;
    uint8_t flags;
} task_worktree_flagged;

static int task_encoding_attr_is_passthrough(const char *attribute) {
    if (GIT_ATTR_IS_UNSPECIFIED(attribute)) return 1;
    if (GIT_ATTR_HAS_VALUE(attribute) && attribute[0] != '\0' &&
        task_encoding_utf(attribute, "8")) {
        return 1;
    }
    return 0;
}

// Single-crossing worktree attribute preflight over packed unique paths:
// optionally flushes attributes once, validates literal paths, queries
// {"filter", "working-tree-encoding"} with git_attr_get_many once per path,
// validates external clean/process drivers in C, and returns only indices
// requiring Go-side Lstat and validation.
static void task_preflight_worktree_paths(task_preflight_result *out,
                                          git_repository *repo,
                                          const size_t *path_offsets,
                                          size_t count,
                                          const char *paths_buf,
                                          size_t paths_len,
                                          int flush_attrs,
                                          int filter_regular_only,
                                          task_worktree_flagged *out_flagged,
                                          size_t *out_flagged_count) {
    git_config *config = NULL;
    memset(out, 0, sizeof(*out));
    if (out_flagged_count) {
        *out_flagged_count = 0;
    }

    if (flush_attrs) {
        int error = git_attr_cache_flush(repo);
        if (error) {
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = error;
            out->failed_op = "refresh attributes";
            return;
        }
    }

    if (count == 0) {
        return;
    }

    if (!path_offsets || !paths_buf || paths_len == 0 || paths_buf[paths_len - 1] != '\0' ||
        !out_flagged || !out_flagged_count) {
        git_error_set(GIT_ERROR_INVALID, "invalid worktree preflight arguments");
        out->kind = TASK_PREFLIGHT_ERR_NATIVE;
        out->native_code = -1;
        out->failed_op = "validate worktree paths";
        return;
    }

    const char *attr_names[2] = {"filter", "working-tree-encoding"};
    static const char *const clean_keys[2] = {"clean", "process"};
    size_t flagged = 0;

    for (size_t i = 0; i < count; i++) {
        size_t path_off = path_offsets[i];
        if (path_off >= paths_len) {
            git_error_set(GIT_ERROR_INVALID, "worktree preflight path offset out of bounds");
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = -1;
            out->failed_op = "validate worktree paths";
            goto cleanup;
        }
        const char *path = paths_buf + path_off;

        int path_status = task_preflight_check_literal_path(path);
        if (path_status != 0) {
            out->path = strdup(path);
            if (!out->path) {
                git_error_set_oom();
                out->kind = TASK_PREFLIGHT_ERR_NATIVE;
                out->native_code = -1;
                out->failed_op = "validate worktree path";
            } else {
                out->kind = path_status == 1 ? TASK_PREFLIGHT_ERR_INVALID_PATH
                                             : TASK_PREFLIGHT_ERR_UNSAFE_PATH;
            }
            goto cleanup;
        }

        const char *values[2] = {NULL, NULL};
        int error = git_attr_get_many(values, repo, GIT_ATTR_CHECK_FILE_THEN_INDEX,
                                      path, 2, attr_names);
        if (error) {
            out->kind = TASK_PREFLIGHT_ERR_NATIVE;
            out->native_code = error;
            out->failed_op = "read worktree attributes";
            goto cleanup;
        }

        uint8_t flags = TASK_WORKTREE_ATTR_NONE;
        if (git_attr_value(values[0]) == GIT_ATTR_VALUE_STRING && values[0][0] != '\0') {
            if (!filter_regular_only) {
                if (task_check_external_filter(out, repo, &config, path,
                                               values[0], clean_keys, 2) < 0) {
                    goto cleanup;
                }
            } else {
                task_preflight_result filter_res;
                memset(&filter_res, 0, sizeof(filter_res));
                if (task_check_external_filter(&filter_res, repo, &config, path,
                                               values[0], clean_keys, 2) < 0) {
                    if (filter_res.kind == TASK_PREFLIGHT_ERR_EXTERNAL_FILTER) {
                        task_preflight_result_free(&filter_res);
                        flags |= TASK_WORKTREE_ATTR_FILTER;
                    } else {
                        *out = filter_res;
                        goto cleanup;
                    }
                }
            }
        }

        if (!task_encoding_attr_is_passthrough(values[1])) {
            flags |= TASK_WORKTREE_ATTR_ENCODING;
        }

        if (flags != TASK_WORKTREE_ATTR_NONE) {
            out_flagged[flagged].index = i;
            out_flagged[flagged].flags = flags;
            flagged++;
        }
    }

    *out_flagged_count = flagged;

cleanup:
    git_config_free(config);
}
*/
import "C"

import (
	"fmt"
	"strings"
	"unsafe"
)

// initializeEncodingFilter must run once, on the initialization OS thread,
// immediately after git_libgit2_init and before publishing any native handles.
func initializeEncodingFilter() error {
	return nativeError("register working-tree-encoding filter", C.task_encoding_register())
}

// encodingComparison scopes comparison-only clean conversions to this handle
// and locked OS thread. Checkout/merge smudge remains strict. Never use this
// around calls which write cleaned worktree content into the object database.
func encodingComparison(repo *C.git_repository) func() {
	previous := C.task_encoding_comparison_begin(repo)
	return func() { C.task_encoding_comparison_end(previous) }
}

// validateEncodingContent performs no writes. Callers hold the repository lock
// and OS thread, select the operation's attribute index/configuration, and pass
// only regular-file content. A whole operation must preflight every affected
// file before it writes any objects, files, indexes, registrations, or refs.
// Clean writes require configured byte-for-byte roundtrips. Callers explicitly
// scope comparison-only reads with encodingComparison, as the public native
// source flags do not distinguish every checkout comparison from a write.
func validateEncodingContent(repo *C.git_repository, path string, data []byte, clean, indexOnly bool) error {
	p, err := cstring(path)
	if err != nil {
		return err
	}
	defer free(p)
	var input *C.char
	if len(data) != 0 {
		input = (*C.char)(unsafe.Pointer(&data[0]))
	}
	var cleanFlag, indexFlag C.int
	if clean {
		cleanFlag = 1
	}
	if indexOnly {
		indexFlag = 1
	}
	return nativeError("preflight working-tree-encoding", C.task_encoding_validate(repo, p, input, C.size_t(len(data)), cleanFlag, indexFlag))
}

// validateEncodingBlob checks working-tree-encoding before looking up id in the
// ODB and validates blob bytes directly in C without copying onto the Go heap.
func validateEncodingBlob(repo *C.git_repository, path *C.char, id *C.git_oid, clean, indexOnly bool) error {
	var cleanFlag, indexFlag C.int
	if clean {
		cleanFlag = 1
	}
	if indexOnly {
		indexFlag = 1
	}
	var failedOp *C.char
	code := C.task_encoding_validate_blob(repo, path, id, cleanFlag, indexFlag, &failedOp)
	if code < 0 {
		op := "preflight working-tree-encoding"
		if failedOp != nil {
			op = C.GoString(failedOp)
		}
		return nativeError(op, code)
	}
	return nil
}

// validateEncodingWorktree checks working-tree-encoding before reading full.
// Unspecified and UTF-8 attributes return immediately without reading full.
func validateEncodingWorktree(repo *C.git_repository, path, full string) error {
	p, err := cstring(path)
	if err != nil {
		return err
	}
	defer free(p)
	var payload unsafe.Pointer
	code := C.task_encoding_prepare(&payload, repo, p, 0)
	if code == C.GIT_PASSTHROUGH {
		return nil
	}
	if err := nativeError("preflight working-tree-encoding", code); err != nil {
		return err
	}
	defer C.task_encoding_cleanup(nil, payload)
	data, err := readRegularFile(full)
	if err != nil {
		return err
	}
	var input *C.char
	if len(data) != 0 {
		input = (*C.char)(unsafe.Pointer(&data[0]))
	}
	return nativeError("preflight working-tree-encoding", C.task_encoding_validate_payload((*C.task_encoding_payload)(payload), input, C.size_t(len(data)), 1))
}

func (r *Repository) validateEncodingWorktreePathForTesting(path, full string) error {
	return r.call("validate worktree encoding", func(repo *C.git_repository) error {
		return validateEncodingWorktree(repo, path, full)
	})
}

func preflightResultError(result *C.task_preflight_result, fallbackOp string) error {
	if result.kind == C.TASK_PREFLIGHT_OK {
		return nil
	}
	defer C.task_preflight_result_free(result)
	switch result.kind {
	case C.TASK_PREFLIGHT_ERR_INVALID_PATH:
		return fmt.Errorf("expected a literal repository-relative path: %q", C.GoString(result.path))
	case C.TASK_PREFLIGHT_ERR_UNSAFE_PATH:
		return fmt.Errorf("unsafe repository-relative path: %q", C.GoString(result.path))
	case C.TASK_PREFLIGHT_ERR_EXTERNAL_FILTER:
		return fmt.Errorf("path %q requires external filter driver %q (%s); tasktool does not execute external drivers; perform this operation with your normal Git workflow and retry (no filter bypass)",
			C.GoString(result.path), C.GoString(result.driver), C.GoString(result.filter_key))
	case C.TASK_PREFLIGHT_ERR_CONFIG:
		return nativeError("read "+C.GoString(result.config_key), result.native_code)
	default:
		op := fallbackOp
		if result.failed_op != nil {
			op = C.GoString(result.failed_op)
		}
		return nativeError(op, result.native_code)
	}
}

// preflightWorktreeIndex validates all regular-file entries in repo's active
// in-memory index (literal path rules, external smudge/process filter drivers,
// and working-tree-encoding blobs) in a single cgo crossing.
func preflightWorktreeIndex(repo *C.git_repository) error {
	var result C.task_preflight_result
	C.task_preflight_index(&result, repo)
	return preflightResultError(&result, "preflight worktree")
}

func sameBackingBytes(a, b []byte) bool {
	if len(a) != len(b) {
		return false
	}
	if len(a) == 0 {
		return true
	}
	return &a[0] == &b[0]
}

func cleanWorktreeBatch(repo *C.git_repository, inputs []WorktreeBlobInput, mode C.int) ([]ID, error) {
	if len(inputs) == 0 {
		return nil, nil
	}
	pathsTotal := 0
	dataTotal := 0
	for i, input := range inputs {
		if err := literalPath(input.Path); err != nil {
			return nil, err
		}
		pathsTotal += len(input.Path) + 1
		if i > 0 && sameBackingBytes(inputs[i-1].Data, input.Data) {
			continue
		}
		dataTotal += len(input.Data)
	}
	entries := make([]C.task_clean_entry, len(inputs))
	pathsBuf := make([]byte, 0, pathsTotal)
	var dataBuf []byte
	if dataTotal > 0 {
		dataBuf = make([]byte, 0, dataTotal)
	}
	for i, input := range inputs {
		pathOff := len(pathsBuf)
		pathsBuf = append(pathsBuf, input.Path...)
		pathsBuf = append(pathsBuf, 0)

		var dataOff int
		if len(input.Data) == 0 {
			dataOff = 0
		} else if i > 0 && sameBackingBytes(inputs[i-1].Data, input.Data) {
			dataOff = int(entries[i-1].data_offset)
		} else {
			dataOff = len(dataBuf)
			dataBuf = append(dataBuf, input.Data...)
		}
		entries[i] = C.task_clean_entry{
			path_offset: C.size_t(pathOff),
			data_offset: C.size_t(dataOff),
			data_len:    C.size_t(len(input.Data)),
		}
	}

	var dataPtr *C.char
	if len(dataBuf) > 0 {
		dataPtr = (*C.char)(unsafe.Pointer(&dataBuf[0]))
	}
	var nativeOIDs []C.git_oid
	var outOIDs *C.git_oid
	if mode != C.TASK_CLEAN_MODE_VALIDATE {
		nativeOIDs = make([]C.git_oid, len(inputs))
		outOIDs = &nativeOIDs[0]
	}

	var result C.task_preflight_result
	C.task_clean_worktree_batch(
		&result,
		repo,
		&entries[0],
		C.size_t(len(entries)),
		(*C.char)(unsafe.Pointer(&pathsBuf[0])),
		C.size_t(len(pathsBuf)),
		dataPtr,
		C.size_t(len(dataBuf)),
		mode,
		outOIDs,
	)
	if err := preflightResultError(&result, "clean worktree batch"); err != nil {
		return nil, err
	}
	if mode == C.TASK_CLEAN_MODE_VALIDATE {
		return nil, nil
	}
	ids := make([]ID, len(inputs))
	for i := range nativeOIDs {
		ids[i] = objectID(&nativeOIDs[i])
	}
	return ids, nil
}

func validateWorktreeContentsBatch(repo *C.git_repository, inputs []WorktreeBlobInput) error {
	_, err := cleanWorktreeBatch(repo, inputs, C.TASK_CLEAN_MODE_VALIDATE)
	return err
}

func hashWorktreeBlobsBatch(repo *C.git_repository, inputs []WorktreeBlobInput) ([]ID, error) {
	return cleanWorktreeBatch(repo, inputs, C.TASK_CLEAN_MODE_HASH)
}

func writeWorktreeBlobsBatch(repo *C.git_repository, inputs []WorktreeBlobInput) ([]ID, error) {
	return cleanWorktreeBatch(repo, inputs, C.TASK_CLEAN_MODE_WRITE)
}

const (
	worktreeAttrEncoding uint8 = C.TASK_WORKTREE_ATTR_ENCODING
	worktreeAttrFilter   uint8 = C.TASK_WORKTREE_ATTR_FILTER
)

type flaggedWorktreePath struct {
	path  string
	flags uint8
}

func preflightWorktreePaths(repo *C.git_repository, paths []string, flushAttrs, filterRegularOnly bool) ([]flaggedWorktreePath, error) {
	if len(paths) == 0 {
		if flushAttrs {
			if err := nativeError("refresh attributes", C.git_attr_cache_flush(repo)); err != nil {
				return nil, err
			}
		}
		return nil, nil
	}

	sortedUnique := true
	for i := 1; i < len(paths); i++ {
		if paths[i] <= paths[i-1] {
			sortedUnique = false
			break
		}
	}

	var unique []string
	pathsTotal := 0
	if sortedUnique {
		unique = paths
		for _, path := range paths {
			if strings.IndexByte(path, 0) >= 0 {
				return nil, fmt.Errorf("expected a literal repository-relative path: %q", path)
			}
			pathsTotal += len(path) + 1
		}
	} else {
		seen := make(map[string]struct{}, len(paths))
		unique = make([]string, 0, len(paths))
		for _, path := range paths {
			if _, ok := seen[path]; ok {
				continue
			}
			if strings.IndexByte(path, 0) >= 0 {
				return nil, fmt.Errorf("expected a literal repository-relative path: %q", path)
			}
			seen[path] = struct{}{}
			unique = append(unique, path)
			pathsTotal += len(path) + 1
		}
	}

	offsets := make([]C.size_t, len(unique))
	pathsBuf := make([]byte, 0, pathsTotal)
	for i, path := range unique {
		offsets[i] = C.size_t(len(pathsBuf))
		pathsBuf = append(pathsBuf, path...)
		pathsBuf = append(pathsBuf, 0)
	}

	outFlagged := make([]C.task_worktree_flagged, len(unique))
	var flushFlag, regularOnlyFlag C.int
	if flushAttrs {
		flushFlag = 1
	}
	if filterRegularOnly {
		regularOnlyFlag = 1
	}

	var result C.task_preflight_result
	var flaggedCount C.size_t
	C.task_preflight_worktree_paths(
		&result,
		repo,
		&offsets[0],
		C.size_t(len(unique)),
		(*C.char)(unsafe.Pointer(&pathsBuf[0])),
		C.size_t(len(pathsBuf)),
		flushFlag,
		regularOnlyFlag,
		&outFlagged[0],
		&flaggedCount,
	)
	if err := preflightResultError(&result, "preflight worktree paths"); err != nil {
		return nil, err
	}
	if flaggedCount == 0 {
		return nil, nil
	}
	flagged := make([]flaggedWorktreePath, int(flaggedCount))
	for i := range flagged {
		entry := outFlagged[i]
		flagged[i] = flaggedWorktreePath{
			path:  unique[int(entry.index)],
			flags: uint8(entry.flags),
		}
	}
	return flagged, nil
}

func checkPreflightLiteralPathForTesting(path string) error {
	p, err := cstring(path)
	if err != nil {
		return fmt.Errorf("expected a literal repository-relative path: %q", path)
	}
	defer free(p)
	switch C.task_preflight_check_literal_path(p) {
	case 0:
		return nil
	case 1:
		return fmt.Errorf("expected a literal repository-relative path: %q", path)
	default:
		return fmt.Errorf("unsafe repository-relative path: %q", path)
	}
}
