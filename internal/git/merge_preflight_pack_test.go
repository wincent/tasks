package git

import (
	"bytes"
	"compress/zlib"
	"crypto/sha1"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"hash/crc32"
	"io"
	"os"
	"path/filepath"
	"sort"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

const (
	packObjectCommit byte = 1
	packObjectTree   byte = 2
	packObjectBlob   byte = 3
	packObjectTag    byte = 4
)

type rawPackObject struct {
	id   ID
	kind byte
	data []byte
}

func newPackObject(t *testing.T, kind byte, data []byte) rawPackObject {
	t.Helper()
	var kindName string
	switch kind {
	case packObjectCommit:
		kindName = "commit"
	case packObjectTree:
		kindName = "tree"
	case packObjectBlob:
		kindName = "blob"
	case packObjectTag:
		kindName = "tag"
	default:
		t.Fatalf("invalid pack object kind: %d", kind)
	}
	hasher := sha1.New()
	fmt.Fprintf(hasher, "%s %d\x00", kindName, len(data))
	hasher.Write(data)
	var id ID
	hasher.Sum(id[:0])
	return rawPackObject{id: id, kind: kind, data: data}
}

// Write a nondelta pack and v2 index from raw in-memory objects without
// invoking Git or relying on a transport fixture.
func writePackfile(t *testing.T, objects string, rawObjects []rawPackObject) {
	t.Helper()
	type entry struct {
		rawPackObject
		offset, crc uint32
	}
	entries := make([]entry, len(rawObjects))
	for i, obj := range rawObjects {
		entries[i] = entry{rawPackObject: obj}
	}
	var pack bytes.Buffer
	pack.WriteString("PACK")
	put := func(buffer *bytes.Buffer, value uint32) {
		var encoded [4]byte
		binary.BigEndian.PutUint32(encoded[:], value)
		buffer.Write(encoded[:])
	}
	put(&pack, 2)
	put(&pack, uint32(len(entries)))
	writer := zlib.NewWriter(io.Discard)
	for i := range entries {
		entry := &entries[i]
		entry.offset = uint32(pack.Len())
		size := len(entry.data)
		first := entry.kind<<4 | byte(size&15)
		size >>= 4
		if size != 0 {
			first |= 128
		}
		pack.WriteByte(first)
		for size != 0 {
			next := byte(size & 127)
			size >>= 7
			if size != 0 {
				next |= 128
			}
			pack.WriteByte(next)
		}
		writer.Reset(&pack)
		if _, err := writer.Write(entry.data); err != nil {
			t.Fatal(err)
		}
		if err := writer.Close(); err != nil {
			t.Fatal(err)
		}
		entry.crc = crc32.ChecksumIEEE(pack.Bytes()[entry.offset:])
	}
	packHash := sha1.Sum(pack.Bytes())
	pack.Write(packHash[:])
	sort.Slice(entries, func(i, j int) bool { return bytes.Compare(entries[i].id[:], entries[j].id[:]) < 0 })
	for i := 1; i < len(entries); i++ {
		if entries[i].id == entries[i-1].id {
			t.Fatalf("duplicate pack object %s", entries[i].id)
		}
	}
	var index bytes.Buffer
	put(&index, 0xff744f63)
	put(&index, 2)
	count := 0
	for bucket := 0; bucket < 256; bucket++ {
		for count < len(entries) && int(entries[count].id[0]) <= bucket {
			count++
		}
		put(&index, uint32(count))
	}
	for _, entry := range entries {
		index.Write(entry.id[:])
	}
	for _, entry := range entries {
		put(&index, entry.crc)
	}
	for _, entry := range entries {
		put(&index, entry.offset)
	}
	index.Write(packHash[:])
	indexHash := sha1.Sum(index.Bytes())
	index.Write(indexHash[:])
	if err := os.MkdirAll(filepath.Join(objects, "pack"), 0700); err != nil {
		t.Fatal(err)
	}
	name := filepath.Join(objects, "pack", "pack-"+hex.EncodeToString(packHash[:]))
	testutil.WriteFile(t, name+".pack", pack.Bytes())
	testutil.WriteFile(t, name+".idx", index.Bytes())
}

// Construct a small nondelta pack and v2 index without invoking Git or relying
// on a transport fixture. Remove loose copies so a cold handle must read packs.
func mergePreflightPack(t *testing.T, objects string) {
	t.Helper()
	var entries []rawPackObject
	var remove []string
	files, err := filepath.Glob(filepath.Join(objects, "??", "*"))
	if err != nil {
		t.Fatal(err)
	}
	for _, file := range files {
		decoded, err := hex.DecodeString(filepath.Base(filepath.Dir(file)) + filepath.Base(file))
		if err != nil || len(decoded) != 20 {
			continue
		}
		var id ID
		copy(id[:], decoded)
		compressed, err := os.Open(file)
		if err != nil {
			t.Fatal(err)
		}
		reader, err := zlib.NewReader(compressed)
		if err != nil {
			compressed.Close()
			t.Fatal(err)
		}
		raw, err := io.ReadAll(reader)
		closeReader, closeFile := reader.Close(), compressed.Close()
		if err != nil || closeReader != nil || closeFile != nil {
			t.Fatalf("read loose object: %v %v %v", err, closeReader, closeFile)
		}
		header, data, ok := bytes.Cut(raw, []byte{0})
		if !ok {
			t.Fatal("invalid loose object")
		}
		name, _, _ := bytes.Cut(header, []byte(" "))
		kind := map[string]byte{
			"commit": packObjectCommit,
			"tree":   packObjectTree,
			"blob":   packObjectBlob,
			"tag":    packObjectTag,
		}[string(name)]
		if kind == 0 {
			t.Fatal("invalid object type")
		}
		entries = append(entries, rawPackObject{id: id, kind: kind, data: data})
		remove = append(remove, file)
	}
	writePackfile(t, objects, entries)
	for _, file := range remove {
		if err := os.Remove(file); err != nil {
			t.Fatal(err)
		}
	}
}
