package git

/*
#include <git2.h>
#include <git2/sys/errors.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include "utf8.h"

enum {
	TASK_TOPIC_BLOB_INVALID_UTF8    = 1 << 0,
	TASK_TOPIC_BLOB_CONFLICT_MARKER = 1 << 1,
	TASK_TOPIC_BLOB_TOPIC_HEADER    = 1 << 2,
};

typedef struct {
	size_t index;
	size_t data_offset;
	size_t data_len;
	uint8_t flags;
} task_topic_blob_entry;

typedef struct {
	task_topic_blob_entry *entries;
	size_t count;
	size_t cap;
	char *data;
	size_t data_len;
	size_t data_cap;
	int failed_code;
	size_t failed_index;
	int failed_has_index;
	const char *failed_op;
} task_topic_scan_result;

static void task_topic_scan_free(task_topic_scan_result *r) {
	if (!r) return;
	free(r->entries);
	free(r->data);
	r->entries = NULL;
	r->count = 0;
	r->cap = 0;
	r->data = NULL;
	r->data_len = 0;
	r->data_cap = 0;
}

static const char *task_topic_memmem(const char *haystack, size_t haystack_len,
                                     const char *needle, size_t needle_len) {
	if (needle_len == 0) {
		return haystack;
	}
	if (haystack_len < needle_len) {
		return NULL;
	}
	const char *cur = haystack;
	size_t remaining = haystack_len - needle_len + 1;
	while (remaining > 0) {
		const char *hit = (const char *)memchr(cur, (unsigned char)needle[0], remaining);
		if (!hit) {
			return NULL;
		}
		if (needle_len == 1 || memcmp(hit + 1, needle + 1, needle_len - 1) == 0) {
			return hit;
		}
		size_t advance = (size_t)(hit - cur) + 1;
		cur += advance;
		remaining -= advance;
	}
	return NULL;
}

static int task_topic_preamble_has_header(const char *data, size_t size, size_t *preamble_len) {
	if (size < 6) {
		if (preamble_len) {
			*preamble_len = size;
		}
		return 0;
	}
	const char *body = task_topic_memmem(data, size, "\n## ", 4);
	size_t header_len = body ? (size_t)(body - data) : size;
	if (preamble_len) {
		*preamble_len = header_len;
	}
	if (header_len < 6) {
		return 0;
	}
	if (memcmp(data, "Topic:", 6) == 0) {
		return 1;
	}
	const char *cur = data;
	const char *end = data + header_len;
	while (cur < end) {
		const char *nl = (const char *)memchr(cur, '\n', (size_t)(end - cur));
		if (!nl) {
			return 0;
		}
		const char *line = nl + 1;
		if ((size_t)(end - line) < 6) {
			return 0;
		}
		if (memcmp(line, "Topic:", 6) == 0) {
			return 1;
		}
		cur = line;
	}
	return 0;
}

static int task_topic_scan_append(task_topic_scan_result *out, size_t index,
                                  uint8_t flags, const char *data, size_t size) {
	if (out->count == out->cap) {
		if (out->cap > SIZE_MAX / 2) {
			return -1;
		}
		size_t new_cap = out->cap ? out->cap * 2 : 16;
		if (new_cap > SIZE_MAX / sizeof(task_topic_blob_entry)) {
			return -1;
		}
		task_topic_blob_entry *next = (task_topic_blob_entry *)realloc(
			out->entries, new_cap * sizeof(task_topic_blob_entry));
		if (!next) {
			return -1;
		}
		out->entries = next;
		out->cap = new_cap;
	}
	size_t offset = out->data_len;
	if (size > 0) {
		if (size > SIZE_MAX - out->data_len) {
			return -1;
		}
		size_t needed = out->data_len + size;
		if (needed > out->data_cap) {
			size_t new_cap = out->data_cap ? out->data_cap : 4096;
			while (new_cap < needed) {
				if (new_cap > SIZE_MAX / 2) {
					new_cap = needed;
					break;
				}
				new_cap *= 2;
			}
			char *next = (char *)realloc(out->data, new_cap);
			if (!next) {
				return -1;
			}
			out->data = next;
			out->data_cap = new_cap;
		}
		memcpy(out->data + offset, data, size);
		out->data_len = needed;
	}
	out->entries[out->count].index = index;
	out->entries[out->count].data_offset = offset;
	out->entries[out->count].data_len = size;
	out->entries[out->count].flags = flags;
	out->count++;
	return 0;
}

static void task_scan_topic_blobs(git_repository *repo, const git_oid *oids,
                                  size_t count, task_topic_scan_result *out) {
	memset(out, 0, sizeof(*out));
	if (count == 0) {
		return;
	}
	git_odb *odb = NULL;
	int rc = git_repository_odb(&odb, repo);
	if (rc < 0) {
		out->failed_code = rc;
		out->failed_op = "open object database";
		return;
	}
	for (size_t i = 0; i < count; i++) {
		git_odb_object *obj = NULL;
		rc = git_odb_read(&obj, odb, &oids[i]);
		if (rc < 0) {
			out->failed_code = rc;
			out->failed_index = i;
			out->failed_has_index = 1;
			out->failed_op = "lookup blob";
			break;
		}
		if (git_odb_object_type(obj) != GIT_OBJECT_BLOB) {
			git_odb_object_free(obj);
			git_blob *blob = NULL;
			rc = git_blob_lookup(&blob, repo, &oids[i]);
			if (rc == 0) {
				git_blob_free(blob);
				git_error_set_str(GIT_ERROR_OBJECT, "object is not a blob");
				rc = GIT_EINVALIDSPEC;
			}
			out->failed_code = rc;
			out->failed_index = i;
			out->failed_has_index = 1;
			out->failed_op = "lookup blob";
			break;
		}
		size_t size = git_odb_object_size(obj);
		const char *data = size > 0 ? (const char *)git_odb_object_data(obj) : "";
		if (size > 0 && !data) {
			git_odb_object_free(obj);
			git_error_set_str(GIT_ERROR_ODB, "blob object has null data");
			out->failed_code = GIT_ERROR;
			out->failed_index = i;
			out->failed_has_index = 1;
			out->failed_op = "lookup blob";
			break;
		}
		uint8_t flags = 0;
		size_t copy_len = size;
		if (size > 0) {
			if (!task_encoding_valid_utf8(data, size)) {
				flags |= TASK_TOPIC_BLOB_INVALID_UTF8;
			}
			if (task_topic_memmem(data, size, "<<<<<<<", 7) != NULL) {
				flags |= TASK_TOPIC_BLOB_CONFLICT_MARKER;
			}
			size_t preamble_len = size;
			if (task_topic_preamble_has_header(data, size, &preamble_len)) {
				flags |= TASK_TOPIC_BLOB_TOPIC_HEADER;
				if (flags == TASK_TOPIC_BLOB_TOPIC_HEADER) {
					copy_len = preamble_len;
				}
			}
		}
		if (flags != 0) {
			if (task_topic_scan_append(out, i, flags, data, copy_len) < 0) {
				git_odb_object_free(obj);
				out->failed_code = 1;
				out->failed_op = "scan topic blobs";
				break;
			}
		}
		git_odb_object_free(obj);
	}
	git_odb_free(odb);
}
*/
import "C"

import (
	"errors"
	"unsafe"
)

// TopicBlobFlag describes why a scanned blob's raw bytes were copied back to Go
// for full validation or topic extraction.
type TopicBlobFlag uint8

const (
	TopicBlobInvalidUTF8    TopicBlobFlag = C.TASK_TOPIC_BLOB_INVALID_UTF8
	TopicBlobConflictMarker TopicBlobFlag = C.TASK_TOPIC_BLOB_CONFLICT_MARKER
	TopicBlobTopicHeader    TopicBlobFlag = C.TASK_TOPIC_BLOB_TOPIC_HEADER
)

// TopicBlobMatch holds the copied raw bytes for one flagged blob in a
// ScanTopicBlobs batch. When Flags == TopicBlobTopicHeader, Data contains only
// the preamble up to "\n## " (or EOF if absent); otherwise Data contains the
// full blob bytes.
type TopicBlobMatch struct {
	Index int
	Flags TopicBlobFlag
	Data  []byte
}

// TopicBlobScan contains the flagged blobs from a single-crossing ODB scan.
// If an OID lookup fails, Matches still contains all flagged entries with
// Index < FailedIndex so callers can preserve exact first-error ordering.
type TopicBlobScan struct {
	Matches     []TopicBlobMatch
	FailedIndex int
	FailedErr   error
}

// ScanTopicBlobs reads the requested blob OIDs directly from the ODB in a
// single cgo crossing, validating UTF-8, scanning for merge conflict markers
// ("<<<<<<<"), and checking the preamble before "\n## " for a "Topic:" line.
// Raw bytes are copied back to Go only for blobs that trigger at least one of
// those conditions; clean TopicBlobTopicHeader matches copy only the preamble
// bytes up to "\n## " (or EOF if no delimiter exists).
func (r *Repository) ScanTopicBlobs(ids []ID) (TopicBlobScan, error) {
	if len(ids) == 0 {
		return TopicBlobScan{FailedIndex: -1}, nil
	}
	result := TopicBlobScan{FailedIndex: -1}
	err := r.callNative("scan topic blobs", false, func(repo *C.git_repository) error {
		nativeOIDs := make([]C.git_oid, len(ids))
		for i, id := range ids {
			nativeOIDs[i] = nativeID(id)
		}
		var res C.task_topic_scan_result
		C.task_scan_topic_blobs(repo, &nativeOIDs[0], C.size_t(len(nativeOIDs)), &res)
		defer C.task_topic_scan_free(&res)

		if res.failed_code > 0 {
			return errors.New("scan topic blobs: out of memory")
		}
		if res.failed_code < 0 && res.failed_has_index == 0 {
			op := "scan topic blobs"
			if res.failed_op != nil {
				op = C.GoString(res.failed_op)
			}
			return nativeError(op, res.failed_code)
		}
		var failedErr error
		failedIndex := -1
		if res.failed_code < 0 && res.failed_has_index != 0 {
			op := "lookup blob"
			if res.failed_op != nil {
				op = C.GoString(res.failed_op)
			}
			failedErr = nativeError(op, res.failed_code)
			if uint64(res.failed_index) >= uint64(len(ids)) {
				return errors.New("topic blob failure index out of bounds")
			}
			failedIndex = int(res.failed_index)
		}
		matches, err := decodeTopicBlobMatches(res.entries, uint64(res.count), unsafe.Pointer(res.data), uint64(res.data_len), len(ids))
		if err != nil {
			return err
		}
		result = TopicBlobScan{
			Matches:     matches,
			FailedIndex: failedIndex,
			FailedErr:   failedErr,
		}
		return nil
	})
	if err != nil {
		return TopicBlobScan{FailedIndex: -1}, err
	}
	return result, nil
}

func decodeTopicBlobMatches(entriesPtr *C.task_topic_blob_entry, entryCount uint64, dataPtr unsafe.Pointer, dataLen uint64, maxIndex int) ([]TopicBlobMatch, error) {
	count, err := nativeSliceCount(unsafe.Pointer(entriesPtr), entryCount, "topic blob match count")
	if err != nil {
		return nil, err
	}
	if count == 0 {
		return nil, nil
	}
	raw, err := copyNativeBytes(dataPtr, dataLen, "topic blob data")
	if err != nil {
		return nil, err
	}
	nativeEntries := unsafe.Slice(entriesPtr, count)
	matches := make([]TopicBlobMatch, count)
	for i, entry := range nativeEntries {
		if uint64(entry.index) >= uint64(maxIndex) {
			return nil, errors.New("topic blob match index out of bounds")
		}
		offset := uint64(entry.data_offset)
		length := uint64(entry.data_len)
		if offset > uint64(len(raw)) || length > uint64(len(raw))-offset {
			return nil, errors.New("topic blob match slice out of bounds")
		}
		start := int(offset)
		end := start + int(length)
		matches[i] = TopicBlobMatch{
			Index: int(entry.index),
			Flags: TopicBlobFlag(entry.flags),
			Data:  raw[start:end:end],
		}
	}
	return matches, nil
}
