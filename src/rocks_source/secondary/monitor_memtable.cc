// Monitor-only representation for replaying the live WAL into a secondary.
// ReaderPool serializes catch-up and reads per DB. No concurrent insert, flush,
// compaction or mutation of a returned value is allowed on this representation.
// SST readers, WAL decoding, internal keys and range tombstones remain RocksDB's.
#include <lz4.h>

#include <algorithm>
#include <atomic>
#include <cstring>
#include <deque>
#include <memory>
#include <unordered_map>

#include "db/lookup_key.h"
#include "memory/arena.h"
#include "rocksdb/memtablerep.h"
#include "rocksdb/utilities/object_registry.h"
#include "util/coding.h"
#include "util/hash.h"

namespace {
using namespace ROCKSDB_NAMESPACE;

constexpr size_t kPage = 32 * 1024;
constexpr char kName[] = "CtaMonitorPacked";
thread_local bool decode_failed = false;

// An entry never straddles pages. Invalid, oversized or unprofitable
// compression leaves the original bytes in place.
struct Page {
  size_t size = 0;
  size_t capacity;
  std::unique_ptr<char[]> data;
  int packed = 0;
  uint64_t checksum = 0;

  explicit Page(size_t n) : capacity(n), data(new char[n]) {}

  size_t Seal() {
    if (size > kPage || size < 1024) return 0;
    char block[kPage], check[kPage];
    int n = LZ4_compress_default(data.get(), block, size, size - 1);
    if (n <= 0 || LZ4_decompress_safe(block, check, n, size) != int(size) ||
        std::memcmp(check, data.get(), size) != 0) {
      return 0;
    }
    checksum = Hash64(data.get(), size);
    data.reset(new char[n]);
    std::memcpy(data.get(), block, n);
    packed = n;
    return capacity - n;
  }
};

size_t KeyBytes(const char* row) {
  const Slice key = GetLengthPrefixedSlice(row);
  return (key.data() - row) + key.size();
}

// Keep the normal ordered skip list, replacing only its in-memory payload with
// a page number and offset. RocksDB compares length-prefixed internal keys,
// including the sequence and type, so late keys and overwrites work as usual.
struct Location {
  uint32_t page;
  uint32_t offset;
};

class PackedTable final : public MemTableRep {
  std::unique_ptr<MemTableRep> index_;
  std::deque<Page> pages_;
  std::atomic<size_t> bytes_{0};

  class Cursor final : public MemTableRep::Iterator {
    std::unique_ptr<MemTableRep::Iterator> index_;
    const std::deque<Page>& pages_;
    // RocksDB may pin a previous key/value while advancing a reverse iterator.
    // Retain every touched page through cursor destruction, never just the last.
    mutable std::unordered_map<uint32_t, std::unique_ptr<char[]>> decoded_;

   public:
    explicit Cursor(PackedTable& table)
        : index_(table.index_->GetIterator()), pages_(table.pages_) {}

    bool Valid() const override { return index_->Valid(); }
    void Next() override { index_->Next(); }
    void Prev() override { index_->Prev(); }
    void Seek(const Slice& key, const char* row) override {
      index_->Seek(key, row);
    }
    void SeekForPrev(const Slice& key, const char* row) override {
      index_->SeekForPrev(key, row);
    }
    void SeekToFirst() override { index_->SeekToFirst(); }
    void SeekToLast() override { index_->SeekToLast(); }

    const char* key() const override {
      const char* row = index_->key();
      if (decode_failed) return row;
      Location at;
      const size_t prefix = KeyBytes(row);
      std::memcpy(&at, row + prefix + 1, sizeof(at));
      const Page& page = pages_[at.page];
      if (!page.packed) return page.data.get() + at.offset;
      auto& data = decoded_[at.page];
      if (!data) {
        data.reset(new char[page.size]);
        if (LZ4_decompress_safe(page.data.get(), data.get(), page.packed,
                                page.size) != int(page.size) ||
            Hash64(data.get(), page.size) != page.checksum) {
          // MemTableRep::Iterator has no Status. The index entry has the
          // correct internal key and a zero-length value. It stays pinned
          // while unwinding. Rust must discard the entire affected scan.
          decode_failed = true;
          return row;
        }
      }
      return data.get() + at.offset;
    }
  };

 public:
  PackedTable(const KeyComparator& cmp, Allocator* allocator,
              const SliceTransform* transform, Logger* logger)
      : MemTableRep(allocator),
        index_(SkipListFactory().CreateMemTableRep(cmp, allocator, transform,
                                                   logger)) {}

  KeyHandle Allocate(size_t length, char** out) override {
    if (pages_.empty() || length > pages_.back().capacity - pages_.back().size) {
      if (!pages_.empty()) bytes_ -= pages_.back().Seal();
      pages_.emplace_back(std::max(kPage, length));
      bytes_ += pages_.back().capacity + sizeof(Page);
    }
    Page& page = pages_.back();
    *out = page.data.get() + page.size;
    page.size += length;
    return *out;
  }

  bool InsertKey(KeyHandle handle) override {
    const char* row = static_cast<const char*>(handle);
    const Location at{uint32_t(pages_.size() - 1),
                      uint32_t(row - pages_.back().data.get())};
    const size_t prefix = KeyBytes(row);
    char* key;
    KeyHandle node = index_->Allocate(prefix + 1 + sizeof(at), &key);
    std::memcpy(key, row, prefix);
    key[prefix] = 0;
    std::memcpy(key + prefix + 1, &at, sizeof(at));
    return index_->InsertKey(node);
  }
  void Insert(KeyHandle handle) override { InsertKey(handle); }
  bool Contains(const char* key) const override { return index_->Contains(key); }
  size_t ApproximateMemoryUsage() override { return bytes_.load(); }

  // RocksDB 11.8.1's default MemTableRep::Get does not destroy the iterator.
  // Own it here so a point lookup also releases all of its decoded pages.
  void Get(const LookupKey& key, void* arg,
           bool (*visit)(void*, const char*)) override {
    Cursor it(*this);
    it.Seek(key.internal_key(), key.memtable_key().data());
    while (it.Valid() && visit(arg, it.key())) it.Next();
  }

  Iterator* GetIterator(Arena* arena) override {
    if (!arena) return new Cursor(*this);
    return new (arena->AllocateAligned(sizeof(Cursor))) Cursor(*this);
  }
};

class Factory final : public MemTableRepFactory {
 public:
  const char* Name() const override { return kName; }
  bool CanHandleDuplicatedKey() const override { return true; }
  MemTableRep* CreateMemTableRep(const MemTableRep::KeyComparator& cmp,
                                Allocator* allocator,
                                const SliceTransform* transform,
                                Logger* logger) override {
    return new PackedTable(cmp, allocator, transform, logger);
  }
};
}  // namespace

extern "C" void cta_register_monitor_memtable() {
  ObjectLibrary::Default()->AddFactory<MemTableRepFactory>(
      kName, [](const std::string&, std::unique_ptr<MemTableRepFactory>* holder,
                std::string*) {
        *holder = std::make_unique<Factory>();
        return holder->get();
      });
}

extern "C" bool cta_take_monitor_decode_error() {
  const bool failed = decode_failed;
  decode_failed = false;
  return failed;
}
