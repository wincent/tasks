#ifndef TASK_RAW_TREE_H
#define TASK_RAW_TREE_H

#include <git2.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef struct {
	const char *name;
	size_t name_len;
	const unsigned char *oid;
	uint32_t mode;
	int is_tree;
	size_t next_pos;
} task_raw_entry;

static inline int task_parse_raw_entry(const unsigned char *data, size_t len,
                                       size_t pos, task_raw_entry *out) {
	uint32_t mode = 0;
	size_t p = pos;
	while (p < len && data[p] != ' ') {
		if (data[p] < '0' || data[p] > '7') {
			return -1;
		}
		if (p - pos >= 7 || mode > (0xffffu >> 3)) {
			return -1;
		}
		mode = (mode << 3) | (uint32_t)(data[p] - '0');
		p++;
	}
	if (p == pos || p >= len) {
		return -1;
	}
	p++; // skip ' '
	const unsigned char *nul = (const unsigned char *)memchr(data + p, '\0', len - p);
	if (!nul) {
		return -1;
	}
	size_t name_len = (size_t)(nul - (data + p));
	if (name_len == 0) {
		return -1;
	}
	size_t oid_pos = p + name_len + 1;
	if (oid_pos > len || len - oid_pos < GIT_OID_SHA1_SIZE) {
		return -1;
	}
	out->name = (const char *)(data + p);
	out->name_len = name_len;
	out->oid = data + oid_pos;
	out->mode = mode;
	out->is_tree = ((mode & 0170000u) == 0040000u);
	out->next_pos = oid_pos + GIT_OID_SHA1_SIZE;
	return 0;
}

static inline int task_tree_name_cmp(const task_raw_entry *a, const task_raw_entry *b) {
	size_t min_len = a->name_len < b->name_len ? a->name_len : b->name_len;
	int cmp = memcmp(a->name, b->name, min_len);
	if (cmp != 0) {
		return cmp;
	}
	if (a->name_len == b->name_len) {
		if (a->is_tree == b->is_tree) {
			return 0;
		}
		return a->is_tree ? 1 : -1;
	}
	int ac = a->name_len > min_len ? (unsigned char)a->name[min_len] : (a->is_tree ? '/' : 0);
	int bc = b->name_len > min_len ? (unsigned char)b->name[min_len] : (b->is_tree ? '/' : 0);
	return ac - bc;
}

static inline size_t task_common_prefix(const unsigned char *a, size_t a_len,
                                        const unsigned char *b, size_t b_len) {
	size_t limit = a_len < b_len ? a_len : b_len;
	size_t i = 0;
	while (i + sizeof(uint64_t) <= limit) {
		uint64_t wa, wb;
		memcpy(&wa, a + i, sizeof(wa));
		memcpy(&wb, b + i, sizeof(wb));
		if (wa != wb) {
			break;
		}
		i += sizeof(uint64_t);
	}
	while (i < limit && a[i] == b[i]) {
		i++;
	}
	return i;
}

static inline size_t task_common_suffix(const unsigned char *a, size_t a_len,
                                        const unsigned char *b, size_t b_len,
                                        size_t max_len) {
	size_t i = 0;
	while (i + sizeof(uint64_t) <= max_len) {
		uint64_t wa, wb;
		memcpy(&wa, a + a_len - i - sizeof(uint64_t), sizeof(wa));
		memcpy(&wb, b + b_len - i - sizeof(uint64_t), sizeof(wb));
		if (wa != wb) {
			break;
		}
		i += sizeof(uint64_t);
	}
	while (i < max_len && a[a_len - 1 - i] == b[b_len - 1 - i]) {
		i++;
	}
	return i;
}

#endif
