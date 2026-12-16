#ifndef BTRFS_FSKIT_BRIDGE_H
#define BTRFS_FSKIT_BRIDGE_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct BtrfsVolume BtrfsVolume;
typedef struct BtrfsDirectory BtrfsDirectory;
typedef struct BtrfsRanges BtrfsRanges;

// Reuse the same partition for every session on a resource. Opens borrow
// the partition for the call only. Free it once after the last open.
BtrfsRanges *_Nonnull btrfs_fskit_ranges(void);
void btrfs_fskit_free_ranges(BtrfsRanges *_Nonnull ranges);

typedef enum {
    BTRFS_OK, BTRFS_IO, BTRFS_CORRUPT, BTRFS_UNSUPPORTED, BTRFS_NOT_FOUND,
    BTRFS_NOT_DIRECTORY, BTRFS_IS_DIRECTORY, BTRFS_END, BTRFS_BAD_COOKIE,
    BTRFS_NO_ATTRIBUTE, BTRFS_PERMISSION_DENIED, BTRFS_INVALID_OPTION,
    BTRFS_READ_ONLY, BTRFS_NO_SPACE, BTRFS_EXISTS, BTRFS_NOT_EMPTY,
    BTRFS_BUSY, BTRFS_TOO_MANY_LINKS, BTRFS_QUOTA_EXCEEDED
} BtrfsStatus;

typedef struct {
    BtrfsVolume *_Nullable handle;
    uint64_t root, total_bytes;
    uint8_t uuid[16];
    const void *_Nullable label;
    size_t label_len;
    bool pending_log; // True only when opening the committed view omitted a log.
    bool degraded; // True only when the filesystem lacks devices.
} BtrfsInfo;

// Zero selects the default subvolume. Only read-only opens can ignore a log;
// only writable opens can defer file data publication until sync.
typedef struct {
    uint64_t subvolume;
    bool ignore_log, buffered, degraded, replay_log;
    uint64_t staging_mib; // Zero selects the default.
} BtrfsOptions;

typedef enum {
    BTRFS_FILE, BTRFS_DIRECTORY, BTRFS_SYMLINK, BTRFS_FIFO, BTRFS_SOCKET,
    BTRFS_CHARACTER, BTRFS_BLOCK
} BtrfsKind;

typedef struct {
    int64_t seconds;
    uint32_t nanos;
} BtrfsTimestamp;

typedef struct {
    uint64_t size, allocated, parent; // Parent is zero when unknown or ambiguous.
    BtrfsTimestamp accessed, modified, changed, created;
    uint32_t mode, uid, gid, nlink, flags; // Darwin st_flags, not raw Btrfs flags.
    uint32_t major, minor; // Only for character and block nodes; never a host device.
    BtrfsKind kind;
    bool has_created;
} BtrfsMetadata;

// Only fields with a corresponding has_* flag participate in the update.
// Mode contains permission and sticky bits only. Times are relative to the Unix epoch.
typedef struct {
    uint64_t size;
    BtrfsTimestamp accessed, modified, changed, created;
    uint32_t mode, uid, gid, flags;
    bool has_flags, has_size, has_accessed, has_modified, has_changed, has_created, has_mode, has_uid, has_gid;
} BtrfsSetAttributes;

typedef struct {
    const void *_Nullable data;
    size_t length;
} BtrfsBytes;

typedef struct {
    uint64_t inode;
    const void *_Nullable name;
    size_t name_len;
    BtrfsKind kind;
} BtrfsEntry;

// Fill exactly length bytes synchronously; never retain the buffer. Reads may
// overlap on different worker threads. Writes and flushes exclude all other I/O.
// Read-only opens borrow the context and function through close or failed open.
// Use direct I/O only when direct is true, never as a fallback for cached I/O.
typedef bool (*BtrfsRead)(void *_Nonnull context, uint64_t offset,
                          void *_Nonnull buffer, size_t length, bool direct);

// Out parameters are initialized, exclusive caller storage, valid only on OK.
// The handle owns the label. Copy before close. Calls may overlap, but close
// must run exactly once, after all calls have returned.
BtrfsStatus btrfs_fskit_open(void *_Nonnull context, BtrfsRead _Nonnull read,
                              uint64_t bytes, BtrfsInfo *_Nonnull out);
// open defaults to permissive. open_with_policy borrows the NUL-terminated
// FSKit -P argument for this call only. The policy is immutable until close.
BtrfsStatus btrfs_fskit_open_with_policy(void *_Nonnull context, BtrfsRead _Nonnull read,
                                         uint64_t bytes, const char *_Nonnull policy,
                                         const BtrfsOptions *_Nonnull options,
                                         const BtrfsRanges *_Nonnull ranges, BtrfsInfo *_Nonnull out);

// Delayed writes use the same kernel buffer cache as synchronous cached
// writes, never the direct ranges. Flush waits for the delayed writes.
typedef enum { BTRFS_WRITE_DIRECT, BTRFS_WRITE_CACHED, BTRFS_WRITE_DELAYED } BtrfsWriteMode;

// Accept exactly length bytes without retaining the buffer. A failed operation
// must not report success. Never retry a write through a different path.
typedef bool (*BtrfsWrite)(void *_Nonnull context, uint64_t offset,
                           const void *_Nonnull buffer, size_t length, BtrfsWriteMode mode);
typedef bool (*BtrfsFlush)(void *_Nonnull context);
typedef void (*BtrfsRelease)(void *_Nonnull context);

// Transfers one retained, exclusive context even on failure. Keep callbacks and
// exclusive access valid until release runs once on the last user thread (which
// may be after close). Sector size is in bytes. Policy is borrowed as above.
BtrfsStatus btrfs_fskit_open_writable(void *_Nonnull context, BtrfsRead _Nonnull read,
                                      BtrfsWrite _Nonnull write, BtrfsFlush _Nonnull flush,
                                      BtrfsRelease _Nonnull release, uint64_t bytes,
                                      uint32_t sector, const char *_Nonnull policy,
                                      const BtrfsOptions *_Nonnull options,
                                      const BtrfsRanges *_Nonnull ranges, BtrfsInfo *_Nonnull out);
// Only a regular image supplied by a read-only file URL may use zoned emulation.
// Both NUL-terminated strings are borrowed until return.
BtrfsStatus btrfs_fskit_open_zoned(const char *_Nonnull path, const char *_Nonnull policy,
                                    const BtrfsOptions *_Nonnull options, BtrfsInfo *_Nonnull out);
// Flush buffered writes before release. Close consumes the handle even on error.
BtrfsStatus btrfs_fskit_close(BtrfsVolume *_Nonnull volume);
BtrfsStatus btrfs_fskit_check_write(const BtrfsVolume *_Nonnull volume, uint64_t inode);
// Metadata always contains on-disk Unix ownership and mode, not FSKit attributes.
BtrfsStatus btrfs_fskit_metadata(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                  BtrfsMetadata *_Nonnull out);
BtrfsStatus btrfs_fskit_lookup(const BtrfsVolume *_Nonnull volume, uint64_t parent,
                                const void *_Nonnull name, size_t length, uint64_t *_Nonnull out);

// An open retains the item until close with no retained modes. Fixed-identity
// sessions recheck access on each request. Reclaim drops cached listings only.
BtrfsStatus btrfs_fskit_open_item(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                   bool read, bool write);
BtrfsStatus btrfs_fskit_close_item(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                    bool retained);
// Append a reservation at physical EOF. A temporary reservation is released
// past the final visible EOF on close with no retained modes.
BtrfsStatus btrfs_fskit_preallocate(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                     uint64_t length, bool persist, uint64_t *_Nonnull allocated);
void btrfs_fskit_reclaim(const BtrfsVolume *_Nonnull volume, uint64_t inode);

// A zero resume verifier starts or rewinds. Otherwise resume that exact listing.
// Each successful call returns an immutable snapshot including both dots. Free it
// once after all entry calls have returned and all borrowed names are copied.
BtrfsStatus btrfs_fskit_entries(const BtrfsVolume *_Nonnull volume, uint64_t parent,
                                 uint64_t resume, uint64_t *_Nonnull verifier,
                                 const BtrfsDirectory *_Nullable *_Nonnull out);
BtrfsStatus btrfs_fskit_entry(const BtrfsDirectory *_Nonnull directory, uint64_t index,
                               BtrfsEntry *_Nonnull out);
void btrfs_fskit_free_entries(const BtrfsDirectory *_Nonnull directory);

// Return each successful result, even an empty one, unchanged to free_bytes
// exactly once. Only list_xattrs uses NUL delimiters, one after each name.
BtrfsStatus btrfs_fskit_read_link(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                   BtrfsBytes *_Nonnull out);
BtrfsStatus btrfs_fskit_get_xattr(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                   const void *_Nonnull name, size_t length, BtrfsBytes *_Nonnull out);
BtrfsStatus btrfs_fskit_list_xattrs(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                     BtrfsBytes *_Nonnull out);
void btrfs_fskit_free_bytes(BtrfsBytes bytes);

BtrfsStatus btrfs_fskit_read(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                              uint64_t offset, void *_Nonnull buffer, size_t length,
                              size_t *_Nonnull out);

// Mutations borrow their inputs only until return and reject read-only handles.
// Only buffered file writes can defer publication. Attribute changes publish together.
// Names are raw components. Only symlinks take a target. Removal and rename
// check the expected inode of each named object. A null over forbids replacement.
// Exclusive requires a missing destination; swap requires its exact inode.
BtrfsStatus btrfs_fskit_create(const BtrfsVolume *_Nonnull volume, uint64_t parent,
                               BtrfsBytes name, BtrfsKind kind, const BtrfsSetAttributes *_Nonnull attrs,
                               const BtrfsBytes *_Nullable target, uint64_t *_Nonnull out);
BtrfsStatus btrfs_fskit_link(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                             uint64_t parent, BtrfsBytes name);
BtrfsStatus btrfs_fskit_remove(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                               uint64_t parent, BtrfsBytes name);
#define BTRFS_RENAME_EXCLUSIVE 1u
#define BTRFS_RENAME_SWAP 2u
BtrfsStatus btrfs_fskit_rename(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                               uint64_t parent, BtrfsBytes name, uint64_t destination,
                               BtrfsBytes new_name, const uint64_t *_Nullable over, uint32_t flags);
BtrfsStatus btrfs_fskit_write(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                               uint64_t offset, const void *_Nonnull buffer, size_t length,
                               size_t *_Nonnull out);
// UTF-8 without embedded NULs; zero bytes clear the label.
BtrfsStatus btrfs_fskit_set_label(const BtrfsVolume *_Nonnull volume, BtrfsBytes label);
// On success a flags request returns both aliases of each stored protection bit.
BtrfsStatus btrfs_fskit_set_attributes(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                       BtrfsSetAttributes *_Nonnull changes);

#define BTRFS_XATTR_SET 0u
#define BTRFS_XATTR_CREATE 1u
#define BTRFS_XATTR_REPLACE 2u
#define BTRFS_XATTR_DELETE 3u

// Only DELETE takes a null value. An empty value may have a null data pointer.
BtrfsStatus btrfs_fskit_set_xattr(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                  const void *_Nonnull name, size_t length,
                                  const BtrfsBytes *_Nullable value, uint32_t policy);
uint64_t btrfs_fskit_available_bytes(const BtrfsVolume *_Nonnull volume);
BtrfsStatus btrfs_fskit_sync(const BtrfsVolume *_Nonnull volume);

#endif
