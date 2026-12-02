package git

/*
#include <git2.h>
#include <git2/sys/config.h>
#include <git2/sys/errors.h>
#include <git2/sys/repository.h>
#include <stdlib.h>
#include <string.h>
#include <stdatomic.h>

// The 1.9 public backend interface supports an immutable per-handle overlay.
// Memory-backend constructors declared in 1.9 headers are not exported by the
// shared library. Use its supported file parser, never private symbols.
typedef struct {
 atomic_size_t references;
 size_t count;
 size_t capacity;
 git_config_backend_entry **entries;
 git_config_backend_entry *packed;
 char *strings;
} task_config_data;

typedef struct {
 git_config_backend base;
 task_config_data *data;
} task_config_overlay;

typedef struct {
 git_config_backend_entry base;
 task_config_data *owner;
} task_config_reference;

typedef struct {
 git_config_iterator base;
 task_config_data *data;
 size_t position;
} task_config_iterator;

typedef struct {
 size_t name_off;
 size_t value_off;
 size_t origin_off;
 size_t backend_off;
 int has_value;
 int level;
 unsigned int depth;
} task_config_record_spec;

typedef struct {
 git_buf system;
 git_buf xdg;
 git_buf global;
 int has_system;
 int has_xdg;
 int has_global;
 const char *gitdir;
 const char *commondir;
 char *branch;
} task_config_locations;

static void task_config_entry_free(git_config_backend_entry *entry) {
 if (!entry) return;
 free((void *)entry->entry.name);
 free((void *)entry->entry.value);
 free((void *)entry->entry.origin_path);
 free((void *)entry->entry.backend_type);
 free(entry);
}
static git_config_backend_entry *task_config_entry_new(const char *name, const char *value, git_config_level_t level) {
 git_config_backend_entry *entry = calloc(1, sizeof(*entry));
 if (!entry) return NULL;
 entry->free = task_config_entry_free;
 entry->entry.name = strdup(name);
 entry->entry.value = value ? strdup(value) : NULL;
 entry->entry.level = level;
 entry->entry.backend_type = strdup("command line");
 if (!entry->entry.name || !entry->entry.backend_type || (value && !entry->entry.value)) {
  task_config_entry_free(entry);
  return NULL;
 }
 return entry;
}
static git_config_backend_entry *task_config_entry_copy(const git_config_entry *source) {
 git_config_backend_entry *copy = task_config_entry_new(source->name, source->value, source->level);
 if (!copy) return NULL;
 copy->entry.include_depth = source->include_depth;
 free((void *)copy->entry.backend_type);
 copy->entry.backend_type = source->backend_type ? strdup(source->backend_type) : NULL;
 if (source->backend_type && !copy->entry.backend_type) {
  task_config_entry_free(copy);
  return NULL;
 }
 if (source->origin_path && !(copy->entry.origin_path = strdup(source->origin_path))) {
  task_config_entry_free(copy);
  return NULL;
 }
 return copy;
}
static git_config_backend_entry *task_config_entry_at(task_config_data *data, size_t i) {
 return data->packed ? &data->packed[i] : data->entries[i];
}
static void task_config_data_release(task_config_data *data) {
 if (!data) return;
 if (atomic_fetch_sub_explicit(&data->references, 1, memory_order_acq_rel) != 1) return;
 if (data->entries) {
  for (size_t i = 0; i < data->count; i++) task_config_entry_free(data->entries[i]);
  free(data->entries);
 }
 free(data->packed);
 free(data->strings);
 free(data);
}
static void task_config_backend_free(git_config_backend *backend) {
 if (!backend) return;
 task_config_overlay *overlay = (task_config_overlay *)backend;
 task_config_data_release(overlay->data);
 free(overlay);
}
static int task_config_open(git_config_backend *backend, git_config_level_t level, const git_repository *repo) {
 (void)repo;
 (void)backend;
 (void)level;
 return 0;
}
static void task_config_reference_free(git_config_backend_entry *entry) {
 task_config_reference *reference = (task_config_reference *)entry;
 task_config_data_release(reference->owner);
 free(reference);
}
static int task_config_get(git_config_backend *backend, const char *key, git_config_backend_entry **out) {
 task_config_data *data = ((task_config_overlay *)backend)->data;
 for (size_t i = data->count; i > 0; i--) {
  git_config_entry *entry = &task_config_entry_at(data, i - 1)->entry;
  if (!strcmp(entry->name, key)) {
   task_config_reference *reference = calloc(1, sizeof(*reference));
   if (!reference) return GIT_ERROR;
   reference->base.entry = *entry;
   reference->base.free = task_config_reference_free;
   reference->owner = data;
   atomic_fetch_add_explicit(&data->references, 1, memory_order_relaxed);
   *out = &reference->base;
   return 0;
  }
 }
 return GIT_ENOTFOUND;
}
static int task_config_snapshot(git_config_backend **out, git_config_backend *backend);
static int task_config_iterator_next(git_config_backend_entry **out, git_config_iterator *iterator) {
 task_config_iterator *iter = (task_config_iterator *)iterator;
 if (iter->position == iter->data->count) return GIT_ITEROVER;
 *out = task_config_entry_at(iter->data, iter->position++);
 return 0;
}
static void task_config_iterator_free(git_config_iterator *iterator) {
 task_config_iterator *iter = (task_config_iterator *)iterator;
 task_config_data_release(iter->data);
 free(iter);
}
static int task_config_iterate(git_config_iterator **out, git_config_backend *backend) {
 task_config_iterator *iter = calloc(1, sizeof(*iter));
 if (!iter) return GIT_ERROR;
 task_config_data *data = ((task_config_overlay *)backend)->data;
 atomic_fetch_add_explicit(&data->references, 1, memory_order_relaxed);
 iter->data = data;
 iter->base.backend = backend;
 iter->base.next = task_config_iterator_next;
 iter->base.free = task_config_iterator_free;
 *out = &iter->base;
 return 0;
}
static task_config_overlay *task_config_overlay_wrap(task_config_data *data) {
 task_config_overlay *overlay = calloc(1, sizeof(*overlay));
 if (!overlay) return NULL;
 atomic_fetch_add_explicit(&data->references, 1, memory_order_relaxed);
 overlay->data = data;
 overlay->base.version = GIT_CONFIG_BACKEND_VERSION;
 overlay->base.readonly = 1;
 overlay->base.open = task_config_open;
 overlay->base.get = task_config_get;
 overlay->base.iterator = task_config_iterate;
 overlay->base.snapshot = task_config_snapshot;
 overlay->base.free = task_config_backend_free;
 return overlay;
}
static task_config_overlay *task_config_new(size_t count) {
 task_config_data *data = calloc(1, sizeof(*data));
 if (!data) return NULL;
 atomic_init(&data->references, 1);
 if (count) {
  data->entries = calloc(count, sizeof(*data->entries));
  if (!data->entries) { free(data); return NULL; }
 }
 data->count = count;
 data->capacity = count;
 task_config_overlay *overlay = task_config_overlay_wrap(data);
 task_config_data_release(data);
 return overlay;
}
static int task_config_snapshot(git_config_backend **out, git_config_backend *backend) {
 task_config_overlay *source = (task_config_overlay *)backend;
 task_config_overlay *copy = task_config_overlay_wrap(source->data);
 if (!copy) return GIT_ERROR;
 *out = &copy->base;
 return 0;
}
static int task_config_from_pairs(git_config_backend **out, char **values, size_t count) {
 task_config_overlay *overlay = task_config_new(count);
 if (!overlay) return GIT_ERROR;
 for (size_t i = 0; i < count; i++) {
  overlay->data->entries[i] = task_config_entry_new(values[i*2], values[i*2+1], GIT_CONFIG_LEVEL_APP);
  if (!overlay->data->entries[i]) { task_config_backend_free(&overlay->base); return GIT_ERROR; }
 }
 *out = &overlay->base;
 return 0;
}
static int task_config_from_records(git_config **out, const task_config_record_spec *specs,
 size_t count, const char *strings, size_t strings_len) {
 task_config_data *data = calloc(1, sizeof(*data));
 if (!data) return GIT_ERROR;
 atomic_init(&data->references, 1);
 data->count = count;
 if (strings_len > 0) {
  data->strings = malloc(strings_len);
  if (!data->strings) { task_config_data_release(data); return GIT_ERROR; }
  memcpy(data->strings, strings, strings_len);
 }
 if (count > 0) {
  data->packed = calloc(count, sizeof(*data->packed));
  if (!data->packed) { task_config_data_release(data); return GIT_ERROR; }
  for (size_t i = 0; i < count; i++) {
   git_config_entry *entry = &data->packed[i].entry;
   entry->name = data->strings + specs[i].name_off;
   entry->value = specs[i].has_value ? (data->strings + specs[i].value_off) : NULL;
   entry->origin_path = data->strings + specs[i].origin_off;
   entry->backend_type = data->strings + specs[i].backend_off;
   entry->level = (git_config_level_t)specs[i].level;
   entry->include_depth = specs[i].depth;
  }
 }
 task_config_overlay *overlay = task_config_overlay_wrap(data);
 task_config_data_release(data);
 if (!overlay) return GIT_ERROR;
 git_config *cfg = NULL;
 int code = git_config_new(&cfg);
 if (code < 0) { task_config_backend_free(&overlay->base); return code; }
 code = git_config_add_backend(cfg, &overlay->base, GIT_CONFIG_LEVEL_APP, NULL, 1);
 if (code < 0) { task_config_backend_free(&overlay->base); git_config_free(cfg); return code; }
 *out = cfg;
 return 0;
}
static int task_config_append(task_config_overlay *overlay, const git_config_entry *entry) {
 task_config_data *data = overlay->data;
 git_config_backend_entry *copy = task_config_entry_copy(entry);
 if (!copy) return GIT_ERROR;
 if (data->count == data->capacity) {
  size_t next = data->capacity ? data->capacity * 2 : 16;
  git_config_backend_entry **entries = realloc(data->entries, next * sizeof(*entries));
  if (!entries) { task_config_entry_free(copy); return GIT_ERROR; }
  data->entries = entries;
  data->capacity = next;
 }
 data->entries[data->count++] = copy;
 return 0;
}
static int task_config_append_file(task_config_overlay *overlay, const git_config_entry *entry,
 const char *name, const char *origin) {
 git_config_entry copy = *entry;
 copy.name = name;
 copy.origin_path = origin;
 copy.include_depth = 0;
 return task_config_append(overlay, &copy);
}
static int task_config_parse_input(git_config **out, const char *path) {
 git_config *config = NULL;
 int result = git_config_new(&config);
 if (result < 0) return result;
 result = git_config_add_file_ondisk(config, path, GIT_CONFIG_LEVEL_APP, NULL, 0);
 if (result < 0) {
  git_config_free(config);
  return result;
 }
 *out = config;
 return 0;
}
static size_t task_config_count(git_config_backend *backend) {
 return ((task_config_overlay *)backend)->data->count;
}
static git_config_entry *task_config_at(git_config_backend *backend, size_t i) {
 return &task_config_entry_at(((task_config_overlay *)backend)->data, i)->entry;
}
// Capture the symbolic target once; checking HEAD then letting the parser
// reread the live HEAD would race with detach/checkout.
static int task_config_branch_target(char **out, const git_repository *repo) {
 git_reference *head = NULL;
 int result = git_reference_lookup(&head, (git_repository *)repo, "HEAD");
 if (result == GIT_ENOTFOUND) { git_error_clear(); return 0; }
 if (result < 0) return result;
 const char *target = git_reference_symbolic_target(head);
 if (target && !strncmp(target, "refs/heads/", 11)) {
  *out = strdup(target);
  result = *out ? 1 : GIT_ERROR;
 } else result = 0;
 git_reference_free(head);
 return result;
}
static void task_config_locations_dispose(task_config_locations *loc) {
 git_buf_dispose(&loc->system);
 git_buf_dispose(&loc->xdg);
 git_buf_dispose(&loc->global);
 free(loc->branch);
 loc->branch = NULL;
}
static int task_config_find_locations(task_config_locations *loc, const git_repository *repo, int want_branch) {
 memset(loc, 0, sizeof(*loc));
 int code = git_config_find_system(&loc->system);
 if (code == 0) loc->has_system = 1;
 else if (code == GIT_ENOTFOUND) git_error_clear();
 else { task_config_locations_dispose(loc); return -1; }

 code = git_config_find_xdg(&loc->xdg);
 if (code == 0) loc->has_xdg = 1;
 else if (code == GIT_ENOTFOUND) git_error_clear();
 else { task_config_locations_dispose(loc); return -1; }

 code = git_config_find_global(&loc->global);
 if (code == 0) loc->has_global = 1;
 else if (code == GIT_ENOTFOUND) git_error_clear();
 else { task_config_locations_dispose(loc); return -1; }

 if (repo) {
  loc->gitdir = git_repository_path(repo);
  loc->commondir = git_repository_commondir(repo);
  if (want_branch) {
   code = task_config_branch_target(&loc->branch, repo);
   if (code < 0) { task_config_locations_dispose(loc); return -2; }
  }
 }
 return 0;
}
*/
import "C"

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"
	"unsafe"
)

type configurationSourcePath struct {
	path  string
	level int
}

type configurationLocations struct {
	roots   []configurationSourcePath
	gitdir  string
	branch  string
	home    string
	xdgHome string
}

type cachedEffectiveConfig struct {
	gitdir  string
	branch  string
	home    string
	xdgHome string
	roots   []configurationSourcePath
	files   []configurationFileWitness
	config  *C.git_config
}

// preOpenConfiguration holds a single pre-open capture of global/system/XDG
// and command configuration shared across pre-open validation checks before
// C.git_repository_open_ext or C.task_repository_init. It is never stored on
// environmentConfiguration, so configuration.apply(repo) and later operations
// always perform fresh captures and witness validation.
type preOpenConfiguration struct {
	files     *configurationFileCapture
	sources   []hasconfigSource
	protected []hasconfigRecord
}

// Injected configuration belongs to an individual native handle, not to global
// libgit2 settings or an on-disk config file. Private worktrees receive the same
// command configuration without redirecting their repository or index identity.
type environmentConfiguration struct {
	original        *C.git_config          // native writable local backend, never the effective snapshot
	cached          *cachedEffectiveConfig // last applied immutable effective snapshot
	backend         *C.git_config_backend  // protected, unconditional closure
	commands        *C.git_config_backend  // original command records
	includes        map[string]*C.task_config_overlay
	includeContents map[string][]byte
	includePaths    map[string]string
	parsedFiles     configurationParseCache // ordinary files only; command captures stay frozen
	work            *configurationWork
}

func configurationKey(key string) (string, bool) {
	first, last := strings.IndexByte(key, '.'), strings.LastIndexByte(key, '.')
	if first < 1 || last == len(key)-1 || strings.ContainsAny(key, "\n\x00") {
		return "", false
	}
	for partIndex, part := range []string{key[:first], key[last+1:]} {
		for i, c := range part {
			letter := c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z'
			if !letter && (partIndex == 1 && i == 0 || !(c >= '0' && c <= '9' || c == '-')) {
				return "", false
			}
		}
	}
	return strings.ToLower(key[:first]) + key[first:last+1] + strings.ToLower(key[last+1:]), true
}

func prepareEnvironmentConfiguration() (*environmentConfiguration, error) {
	configuration, _, err := prepareEnvironmentConfigurationWithPreOpen(nil)
	return configuration, err
}

func prepareEnvironmentConfigurationWithPreOpen(work *configurationWork) (*environmentConfiguration, *preOpenConfiguration, error) {
	result := &environmentConfiguration{
		parsedFiles: configurationParseCache{shared: &sharedConfigurationParses},
		work:        work,
	}
	count := 0
	if value := os.Getenv("GIT_CONFIG_COUNT"); value != "" {
		var err error
		count, err = strconv.Atoi(strings.TrimLeft(value, " \t\r\n\v\f"))
		if err != nil || count < 0 || count > 1<<31-1 {
			return nil, nil, errors.New("GIT_CONFIG_COUNT must be a nonnegative decimal integer no larger than 2147483647")
		}
	}
	// Do not allocate from an untrusted count before checking its actual keys.
	values := []*C.char{}
	defer func() {
		for _, value := range values {
			C.free(unsafe.Pointer(value))
		}
	}()
	appendPair := func(key string, value *string) error {
		key, valid := configurationKey(key)
		if !valid || value != nil && strings.ContainsRune(*value, 0) {
			return errors.New("invalid injected Git configuration key or value")
		}
		if key == "safe.directory" {
			return commandOwnershipPolicyError()
		}
		if key == "include.path" {
			if _, err := commandIncludePath(value); err != nil {
				return err
			}
		}
		var nativeValue *C.char
		if value != nil {
			nativeValue = C.CString(*value)
		}
		values = append(values, C.CString(key), nativeValue)
		return nil
	}
	for i := 0; i < count; i++ {
		key, keyExists := os.LookupEnv(fmt.Sprintf("GIT_CONFIG_KEY_%d", i))
		value, valueExists := os.LookupEnv(fmt.Sprintf("GIT_CONFIG_VALUE_%d", i))
		if !keyExists || key == "" || !valueExists {
			return nil, nil, fmt.Errorf("injected Git configuration entry %d requires a nonempty GIT_CONFIG_KEY_%d and GIT_CONFIG_VALUE_%d", i, i, i)
		}
		if err := appendPair(key, &value); err != nil {
			return nil, nil, fmt.Errorf("injected Git configuration entry %d: %w", i, err)
		}
	}
	// Git propagates explicit -c options after counted environment entries.
	parameters, err := configurationParameters(os.Getenv("GIT_CONFIG_PARAMETERS"))
	if err != nil {
		return nil, nil, err
	}
	for i, pair := range parameters {
		if err := appendPair(pair.key, pair.value); err != nil {
			return nil, nil, fmt.Errorf("GIT_CONFIG_PARAMETERS entry %d: %w", i, err)
		}
	}
	if len(values) > 0 {
		code := C.task_config_from_pairs(&result.backend, (**C.char)(unsafe.Pointer(&values[0])), C.size_t(len(values)/2))
		if code < 0 {
			result.close()
			// Native parser diagnostics can contain credential-bearing keys/values.
			return nil, nil, fmt.Errorf("invalid injected Git configuration (libgit2 %d)", int(code))
		}
		result.commands, result.backend = result.backend, nil
	}
	preOpen, affected, err := result.capturePreOpen()
	if err != nil || affected {
		result.close()
		if err == nil {
			err = conditionalOwnershipPolicyError()
		}
		return nil, nil, err
	}
	return result, preOpen, nil
}

func protectedRecordValues(records []hasconfigRecord, name string) []*string {
	var values []*string
	for _, record := range records {
		if record.name == name {
			values = append(values, record.value)
		}
	}
	return values
}

// protectedValues reads system/global and frozen command configuration only.
// Repository-local values and repository-dependent includes cannot relax policy.
func (configuration *environmentConfiguration) protectedValues(name string) ([]*string, error) {
	records, _, err := configuration.protectedRecords()
	if err != nil {
		return nil, err
	}
	return protectedRecordValues(records, name), nil
}

func (configuration *environmentConfiguration) protectedValuesFrom(preOpen *preOpenConfiguration, name string) ([]*string, error) {
	if preOpen != nil {
		return protectedRecordValues(preOpen.protected, name), nil
	}
	return configuration.protectedValues(name)
}

func conditionalOwnershipPolicyError() error {
	return errors.New("safe.directory in a hasconfig-conditional global/system include is unsupported before native ownership validation; move ownership policy to unconditional global/system configuration files")
}

func commandOwnershipPolicyError() error {
	return errors.New("command-scope safe.directory is unsupported: libgit2 checks ownership before applying command configuration")
}

func (configuration *environmentConfiguration) clearCached() {
	if configuration.cached != nil {
		if configuration.cached.config != nil {
			C.git_config_free(configuration.cached.config)
		}
		configuration.cached = nil
	}
}

func (configuration *environmentConfiguration) close() {
	configuration.clearCached()
	if configuration.original != nil {
		C.git_config_free(configuration.original)
		configuration.original = nil
	}
	for _, included := range configuration.includes {
		C.task_config_backend_free(&included.base)
	}
	configuration.includes = nil
	configuration.includeContents = nil
	configuration.includePaths = nil
	configuration.parsedFiles.clear()
	if configuration.commands != nil {
		C.task_config_backend_free(configuration.commands)
		configuration.commands = nil
	}
	if configuration.backend != nil {
		C.task_config_backend_free(configuration.backend)
		configuration.backend = nil
	}
}

func configurationExpandPath(path string) (string, error) {
	// libgit2 1.9 config.c copies non-tilde paths verbatim. Keep cstring's
	// NUL diagnostic, but avoid allocating a native input/output for that case.
	if !strings.HasPrefix(path, "~") {
		if strings.ContainsRune(path, 0) {
			return "", errors.New("Git argument contains NUL")
		}
		return path, nil
	}
	if library.home != "" && (path == "~" || strings.HasPrefix(path, "~/")) {
		if strings.ContainsRune(path, 0) {
			return "", errors.New("Git argument contains NUL")
		}
		if path == "~" {
			return library.home, nil
		}
		return strings.TrimRight(library.home, "/") + path[1:], nil
	}
	value, err := cstring(path)
	if err != nil {
		return "", err
	}
	defer free(value)
	var expanded C.git_buf
	defer C.git_buf_dispose(&expanded)
	if err := nativeError("expand configuration path", C.git_config_parse_path(&expanded, value)); err != nil {
		return "", err
	}
	return C.GoString(expanded.ptr), nil
}

func configurationAbsoluteIncludePath(path string) (string, error) {
	path, err := configurationExpandPath(path)
	if err != nil {
		return "", err
	}
	if !filepath.IsAbs(path) {
		cwd, err := os.Getwd()
		if err != nil {
			return "", errors.New("cannot resolve command Git include")
		}
		path = cwd + string(filepath.Separator) + path
	}
	return path, nil
}

func (configuration *environmentConfiguration) include(path string) (*C.task_config_overlay, error) {
	path, err := configurationAbsoluteIncludePath(path)
	if err != nil {
		return nil, err
	}
	if included, ok := configuration.includes[path]; ok {
		return included, nil
	}
	if configuration.includes == nil {
		configuration.includes = make(map[string]*C.task_config_overlay)
		configuration.includeContents = make(map[string][]byte)
		configuration.includePaths = make(map[string]string)
	}
	identity, ok := configuration.includePaths[path]
	if !ok {
		identity, err = configurationIncludeIdentity(path)
		if err != nil {
			return nil, errors.New("cannot resolve command Git include")
		}
		configuration.includePaths[path] = identity
	}
	data, captured := configuration.includeContents[identity]
	if !captured {
		var readErr error
		file, info, openErr := openConfigurationFile(path, false)
		if openErr == nil {
			data, readErr = readConfigurationFile(file, info)
			readErr = errors.Join(readErr, file.Close())
		} else if !os.IsNotExist(openErr) {
			readErr = openErr
		}
		if readErr != nil {
			return nil, errors.New("cannot read command Git include")
		}
		configuration.includeContents[identity] = data // Missing and empty files are captures too.
		configuration.includePaths[identity] = identity
	}
	included, err := configurationParseInclude(path, data)
	if err != nil {
		return nil, err
	}
	configuration.includes[path] = included
	return included, nil
}

var errConfigurationContainsNUL = errors.New("cannot parse Git configuration containing NUL")

func configurationParseFileRecords(path string, data []byte) ([]hasconfigRecord, error) {
	if len(data) == 0 {
		return nil, nil
	}
	if bytes.IndexByte(data, 0) >= 0 {
		return nil, errConfigurationContainsNUL
	}
	// Mask recursive includes in an immutable private parser input. The native
	// parser preserves syntax, nil values and order; restore lexical origins.
	input, prefix := configurationWithoutIncludes(string(data))
	return configurationParseMaskedFileRecords(path, input, prefix)
}

func configurationParseMaskedFileRecords(path, input, prefix string) ([]hasconfigRecord, error) {
	if len(input) == 0 {
		return nil, nil
	}
	var records []hasconfigRecord
	err := configurationParseMaskedEach(input, prefix, func(entry *C.git_config_entry, name string) error {
		record := hasconfigRecord{
			name:    name,
			origin:  path,
			backend: C.GoString(entry.backend_type),
			level:   int(entry.level),
			depth:   0,
		}
		if entry.value != nil {
			value := C.GoString(entry.value)
			record.value = &value
		}
		records = append(records, record)
		return nil
	})
	if err != nil {
		return nil, err
	}
	return records, nil
}

func configurationParseInclude(path string, data []byte) (*C.task_config_overlay, error) {
	if len(data) == 0 {
		return configurationParseMaskedInclude(path, "", "")
	}
	if bytes.IndexByte(data, 0) >= 0 {
		return nil, errConfigurationContainsNUL
	}
	// Mask recursive includes in an immutable private parser input. The native
	// parser preserves syntax, nil values and order; restore lexical origins.
	input, prefix := configurationWithoutIncludes(string(data))
	return configurationParseMaskedInclude(path, input, prefix)
}

func configurationParseMaskedInclude(path, input, prefix string) (*C.task_config_overlay, error) {
	included := C.task_config_new(0)
	if included == nil {
		return nil, errors.New("cannot allocate included Git configuration")
	}
	if len(input) == 0 {
		return included, nil
	}
	origin := C.CString(path)
	defer free(origin)
	err := configurationParseMaskedEach(input, prefix, func(entry *C.git_config_entry, name string) error {
		key := C.CString(name)
		code := C.task_config_append_file(included, entry, key, origin)
		free(key)
		if code < 0 {
			return errors.New("cannot retain command Git include")
		}
		return nil
	})
	if err != nil {
		C.task_config_backend_free(&included.base)
		return nil, err
	}
	return included, nil
}

func configurationParseMaskedEach(input, prefix string, visit func(entry *C.git_config_entry, name string) error) error {
	if len(input) == 0 {
		return nil
	}
	if strings.ContainsRune(input, 0) {
		return errConfigurationContainsNUL
	}
	file, err := os.CreateTemp("", "task-config-capture-")
	if err != nil {
		return errors.New("cannot create Git include parser input")
	}
	parserPath := file.Name()
	defer os.Remove(parserPath)
	_, writeErr := file.WriteString(input)
	closeErr := file.Close()
	if writeErr != nil || closeErr != nil {
		return errors.New("cannot write Git include parser input")
	}
	nativePath := C.CString(parserPath)
	defer free(nativePath)
	var parsed *C.git_config
	code := C.task_config_parse_input(&parsed, nativePath)
	if code < 0 {
		return fmt.Errorf("cannot parse command Git include (libgit2 %d)", int(code))
	}
	defer C.git_config_free(parsed)
	var iterator *C.git_config_iterator
	if code := C.git_config_iterator_new(&iterator, parsed); code < 0 {
		return fmt.Errorf("cannot iterate command Git include (libgit2 %d)", int(code))
	}
	defer C.git_config_iterator_free(iterator)
	for {
		var entry *C.git_config_entry
		code := C.git_config_next(&entry, iterator)
		if code == C.GIT_ITEROVER {
			break
		}
		if code < 0 {
			return fmt.Errorf("cannot parse command Git include (libgit2 %d)", int(code))
		}
		if entry.include_depth != 0 {
			return errors.New("cannot parse Git configuration without native include expansion")
		}
		name := C.GoString(entry.name)
		if prefix != "" && (strings.HasPrefix(name, prefix+".") || strings.HasPrefix(name, prefix+"if.")) {
			name = "include" + strings.TrimPrefix(name, prefix)
		}
		if err := visit(entry, name); err != nil {
			return err
		}
	}
	return nil
}

// Future children have no config.worktree, even when their parent does.
func (r *Repository) prospectiveWorktreeConfiguration(repo *C.git_repository, name, branch string) (*C.git_config, error) {
	if name == "" || name == "." || name == ".." || strings.ContainsAny(name, "/\\\x00") {
		return nil, errors.New("worktree requires a single registration name")
	}
	common := filepath.Clean(C.GoString(C.git_repository_commondir(repo)))
	context := &configurationContext{gitdir: filepath.Join(common, "worktrees", name), branch: branch}
	configuration := r.configuration
	if configuration == nil {
		configuration = &environmentConfiguration{parsedFiles: configurationParseCache{shared: &sharedConfigurationParses}}
		defer configuration.close()
	}
	records, err := configuration.effectiveRecords(repo, context)
	if err != nil {
		return nil, err
	}
	return configuration.nativeRecords(records)
}

func configurationBackendRecords(backend *C.git_config_backend) []hasconfigRecord {
	var records []hasconfigRecord
	if backend == nil {
		return records
	}
	count := C.task_config_count(backend)
	if count == 0 {
		return records
	}
	records = make([]hasconfigRecord, 0, int(count))
	for i := C.size_t(0); i < count; i++ {
		entry := C.task_config_at(backend, i)
		record := hasconfigRecord{name: C.GoString(entry.name), origin: C.GoString(entry.origin_path), backend: C.GoString(entry.backend_type), level: int(entry.level), depth: uint(entry.include_depth)}
		if entry.value != nil {
			value := C.GoString(entry.value)
			record.value = &value
		}
		records = append(records, record)
	}
	return records
}

func (configuration *environmentConfiguration) loadRecords(path string) ([]hasconfigRecord, error) {
	included, err := configuration.include(path)
	if err != nil {
		return nil, err
	}
	return configurationBackendRecords(&included.base), nil
}

func findConfigurationLocations(repo *C.git_repository, wantBranch bool) (configurationLocations, error) {
	var native C.task_config_locations
	want := C.int(0)
	if wantBranch {
		want = 1
	}
	code := C.task_config_find_locations(&native, repo, want)
	if code == -1 {
		return configurationLocations{}, errors.New("cannot locate default Git configuration")
	}
	if code == -2 {
		return configurationLocations{}, errors.New("cannot read Git include branch context")
	}
	defer C.task_config_locations_dispose(&native)
	locations := configurationLocations{
		roots:   make([]configurationSourcePath, 0, 4),
		home:    os.Getenv("HOME"),
		xdgHome: os.Getenv("XDG_CONFIG_HOME"),
	}
	if native.has_system != 0 {
		locations.roots = append(locations.roots, configurationSourcePath{path: C.GoString(native.system.ptr), level: int(C.GIT_CONFIG_LEVEL_SYSTEM)})
	}
	if native.has_xdg != 0 {
		locations.roots = append(locations.roots, configurationSourcePath{path: C.GoString(native.xdg.ptr), level: int(C.GIT_CONFIG_LEVEL_XDG)})
	}
	if native.has_global != 0 {
		locations.roots = append(locations.roots, configurationSourcePath{path: C.GoString(native.global.ptr), level: int(C.GIT_CONFIG_LEVEL_GLOBAL)})
	}
	if repo != nil {
		locations.gitdir = filepath.Clean(C.GoString(native.gitdir))
		locations.roots = append(locations.roots, configurationSourcePath{path: filepath.Join(C.GoString(native.commondir), "config"), level: int(C.GIT_CONFIG_LEVEL_LOCAL)})
		if native.branch != nil {
			locations.branch = C.GoString(native.branch)
		}
	}
	return locations, nil
}

func parseConfigurationBool(value *string) (bool, error) {
	var raw *C.char
	if value != nil {
		raw = C.CString(*value)
		defer C.free(unsafe.Pointer(raw))
	}
	var parsed C.int
	if C.git_config_parse_bool(&parsed, raw) < 0 {
		return false, errors.New("invalid boolean Git configuration value")
	}
	return parsed != 0, nil
}

func (configuration *environmentConfiguration) sourcesFromLocations(files *configurationFileCapture, locations configurationLocations) ([]hasconfigSource, error) {
	sources := make([]hasconfigSource, 0, len(locations.roots)+1)
	for _, root := range locations.roots {
		var (
			records []hasconfigRecord
			err     error
		)
		if root.level == int(C.GIT_CONFIG_LEVEL_LOCAL) {
			records, err = files.borrowRegularRecords(root.path)
		} else {
			records, err = files.borrowRecords(root.path)
		}
		if err != nil {
			return nil, err
		}
		sources = append(sources, hasconfigSource{records: records, load: files.borrowRecords, level: root.level})
	}
	sources = append(sources, hasconfigSource{records: configurationBackendRecords(configuration.commands), load: configuration.loadRecords, command: true})
	return sources, nil
}

func (configuration *environmentConfiguration) findLocations(repo *C.git_repository, wantBranch bool) (configurationLocations, error) {
	if configuration.work != nil {
		configuration.work.locations++
	}
	return findConfigurationLocations(repo, wantBranch)
}

func (configuration *environmentConfiguration) sources(files *configurationFileCapture) ([]hasconfigSource, error) {
	locations, err := configuration.findLocations(nil, false)
	if err != nil {
		return nil, err
	}
	return configuration.sourcesFromLocations(files, locations)
}

func (configuration *environmentConfiguration) capturePreOpen() (*preOpenConfiguration, bool, error) {
	files := newConfigurationFileCapture(&configuration.parsedFiles)
	files.work = configuration.work
	locations, err := configuration.findLocations(nil, false)
	if err != nil {
		return nil, false, err
	}
	sources, err := configuration.sourcesFromLocations(files, locations)
	if err != nil {
		return nil, false, err
	}
	evaluation := &hasconfigEvaluation{rejectCommandOwnership: true, work: configuration.work}
	records, err := evaluation.evaluate(sources)
	if err != nil {
		return nil, evaluation.protectedOwnership, err
	}
	return &preOpenConfiguration{
		files:     files,
		sources:   sources,
		protected: records,
	}, evaluation.protectedOwnership, nil
}

// Pure analysis: the caller must separately decide how to handle an ownership
// policy native admission cannot evaluate. No ownership setting is changed here.
func (configuration *environmentConfiguration) protectedRecords() ([]hasconfigRecord, bool, error) {
	preOpen, affected, err := configuration.capturePreOpen()
	if err != nil {
		return nil, affected, err
	}
	return preOpen.protected, affected, nil
}

// Ownership admission needs repository-dependent conditions, unlike protected
// bare policy. Scan only global/system sources here: ordinary command branch
// includes retain their existing non-protected scope. Never open a repository
// handle to obtain this context, or ownership admission would already be over.
func (configuration *environmentConfiguration) validateConditionalOwnership(context configurationContext, preOpen *preOpenConfiguration) error {
	var sources []hasconfigSource
	if preOpen != nil {
		sources = preOpen.sources
	} else {
		files := newConfigurationFileCapture(&configuration.parsedFiles)
		files.work = configuration.work
		var err error
		sources, err = configuration.sources(files)
		if err != nil {
			return err
		}
	}
	return (&hasconfigEvaluation{matches: context.matchesOwnership, work: configuration.work}).validateOwnership(sources)
}

func (configuration *environmentConfiguration) effectiveRecords(repo *C.git_repository, context *configurationContext) ([]hasconfigRecord, error) {
	files := newConfigurationFileCapture(&configuration.parsedFiles)
	files.work = configuration.work
	locations, err := configuration.findLocations(repo, context == nil)
	if err != nil {
		return nil, err
	}
	return configuration.effectiveRecordsWithLocations(files, locations, context)
}

func (configuration *environmentConfiguration) effectiveRecordsWithLocations(files *configurationFileCapture, locations configurationLocations, context *configurationContext) ([]hasconfigRecord, error) {
	sources, err := configuration.sourcesFromLocations(files, locations)
	if err != nil {
		return nil, err
	}
	if context == nil {
		context = &configurationContext{gitdir: locations.gitdir, branch: locations.branch}
		// Worktree enablement is determined without command-scope overrides.
		ordinary := &hasconfigEvaluation{matches: context.matches, work: configuration.work}
		// Reuse only inside this capture. With no command records and no
		// worktree layer, the ordinary and final graphs have identical inputs.
		// Otherwise later URLs/overrides can change hasconfig selection.
		reusable := len(sources[len(sources)-1].records) == 0
		var ordinaryRecords []hasconfigRecord
		enabled := false
		var conversionError error
		err := ordinary.evaluateEach(sources[:len(sources)-1], func(record hasconfigRecord) error {
			if reusable {
				ordinaryRecords = append(ordinaryRecords, record)
			}
			if record.name != "extensions.worktreeconfig" || conversionError != nil {
				return nil
			}
			parsed, err := parseConfigurationBool(record.value)
			if err != nil {
				conversionError = errors.New("invalid extensions.worktreeConfig")
				return nil
			}
			enabled = parsed
			return nil
		})
		if err != nil {
			return nil, err
		}
		// Graph errors retain precedence over value conversion errors, as when
		// the full flattened graph was built before inspecting this setting.
		if conversionError != nil {
			return nil, conversionError
		}
		if !enabled && reusable {
			// The traversal borrowed immutable values. Give each output record
			// its own value, just as evaluate does, without copying the slice.
			for i := range ordinaryRecords {
				if ordinaryRecords[i].value != nil {
					value := *ordinaryRecords[i].value
					ordinaryRecords[i].value = &value
				}
			}
			if configuration.work != nil {
				configuration.work.copies += uint64(len(ordinaryRecords))
			}
			return ordinaryRecords, nil
		}
		if enabled {
			records, err := files.borrowRegularRecords(filepath.Join(locations.gitdir, "config.worktree"))
			if err != nil {
				return nil, err
			}
			command := sources[len(sources)-1]
			sources = append(sources[:len(sources)-1], hasconfigSource{records: records, load: files.borrowRecords, level: int(C.GIT_CONFIG_LEVEL_WORKTREE)}, command)
		}
	}
	return (&hasconfigEvaluation{matches: context.matches, work: configuration.work}).evaluate(sources)
}

func configurationNativeRecords(records []hasconfigRecord) (*C.git_config, error) {
	var specs []C.task_config_record_spec
	var slab []byte
	if len(records) > 0 {
		specs = make([]C.task_config_record_spec, len(records))
		slab = make([]byte, 0, len(records)*48)
		interned := make(map[string]C.size_t, 8)
		appendString := func(s string) C.size_t {
			off := C.size_t(len(slab))
			slab = append(slab, s...)
			slab = append(slab, 0)
			return off
		}
		intern := func(s string) C.size_t {
			if off, ok := interned[s]; ok {
				return off
			}
			off := appendString(s)
			interned[s] = off
			return off
		}
		for i, record := range records {
			spec := C.task_config_record_spec{
				name_off:    appendString(record.name),
				origin_off:  intern(record.origin),
				backend_off: intern(record.backend),
				level:       C.int(record.level),
				depth:       C.uint(record.depth),
			}
			if record.value != nil {
				spec.value_off = appendString(*record.value)
				spec.has_value = 1
			}
			specs[i] = spec
		}
	}
	var specPtr *C.task_config_record_spec
	if len(specs) > 0 {
		specPtr = &specs[0]
	}
	var slabPtr *C.char
	if len(slab) > 0 {
		slabPtr = (*C.char)(unsafe.Pointer(&slab[0]))
	}
	var result *C.git_config
	code := C.task_config_from_records(&result, specPtr, C.size_t(len(specs)), slabPtr, C.size_t(len(slab)))
	if code < 0 {
		return nil, errors.New("cannot retain effective Git configuration")
	}
	return result, nil
}

func (configuration *environmentConfiguration) nativeRecords(records []hasconfigRecord) (*C.git_config, error) {
	if work := configuration.work; work != nil {
		work.assemblies++
		work.nativeRecords += uint64(len(records))
		start := time.Now()
		defer func() { work.assemblyTime += time.Since(start) }()
	}
	return configurationNativeRecords(records)
}

func (configuration *environmentConfiguration) canReuseCached(files *configurationFileCapture, locations configurationLocations) bool {
	cached := configuration.cached
	if cached == nil || cached.config == nil {
		return false
	}
	if cached.gitdir != locations.gitdir || cached.branch != locations.branch || cached.home != locations.home || cached.xdgHome != locations.xdgHome {
		return false
	}
	if !slices.Equal(cached.roots, locations.roots) {
		return false
	}
	for _, witness := range cached.files {
		if !files.validateWitness(witness) {
			return false
		}
	}
	return true
}

func configurationWitnessWithinBudget(witnesses []configurationFileWitness) bool {
	total := 0
	for _, w := range witnesses {
		total += len(w.data)
		if total > configurationParseCacheBytes {
			return false
		}
	}
	return true
}

func (configuration *environmentConfiguration) apply(repo *C.git_repository) error {
	locations, err := configuration.findLocations(repo, true)
	if err != nil {
		configuration.clearCached()
		return err
	}
	files := newConfigurationFileCapture(&configuration.parsedFiles)
	files.work = configuration.work
	if configuration.canReuseCached(files, locations) {
		if configuration.original == nil {
			if err := nativeError("retain writable configuration", C.git_repository_config(&configuration.original, repo)); err != nil {
				return err
			}
		}
		return nativeError("apply effective configuration", C.git_repository_set_config(repo, configuration.cached.config))
	}
	configuration.clearCached()
	records, err := configuration.effectiveRecordsWithLocations(files, locations, nil)
	if err != nil {
		return err
	}
	effective, err := configuration.nativeRecords(records)
	if err != nil {
		return err
	}
	if configuration.original == nil {
		if err := nativeError("retain writable configuration", C.git_repository_config(&configuration.original, repo)); err != nil {
			C.git_config_free(effective)
			return err
		}
	}
	if err := nativeError("apply effective configuration", C.git_repository_set_config(repo, effective)); err != nil {
		C.git_config_free(effective)
		return err
	}
	if configurationWitnessWithinBudget(files.witnessOrder) {
		configuration.cached = &cachedEffectiveConfig{
			gitdir:  locations.gitdir,
			branch:  locations.branch,
			home:    locations.home,
			xdgHome: locations.xdgHome,
			roots:   locations.roots,
			files:   files.witnessOrder,
			config:  effective,
		}
	} else {
		C.git_config_free(effective)
	}
	return nil
}

func (configuration *environmentConfiguration) call(repo *C.git_repository, operation string, f func(*C.git_repository) error) (err error) {
	if configuration.work != nil && operation == "repository paths" {
		configuration.work.paths++
	}
	if err := configuration.apply(repo); err != nil {
		return err
	}
	if operation != "write local configuration" {
		return f(repo)
	}
	// Local setters retain their native file backend and lock protocol; effective
	// reads are rebuilt independently at the next operation boundary.
	var effective *C.git_config
	if err := nativeError("retain effective configuration", C.git_repository_config(&effective, repo)); err != nil {
		return err
	}
	defer C.git_config_free(effective)
	if err := nativeError("select writable configuration", C.git_repository_set_config(repo, configuration.original)); err != nil {
		return err
	}
	defer func() {
		err = errors.Join(err, nativeError("restore effective configuration", C.git_repository_set_config(repo, effective)))
	}()
	return f(repo)
}
