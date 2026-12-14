#ifndef BTRFS_FSKIT_BRIDGE_H
#define BTRFS_FSKIT_BRIDGE_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct BtrfsVolume BtrfsVolume;

typedef enum {
    BTRFS_OK, BTRFS_IO, BTRFS_CORRUPT, BTRFS_UNSUPPORTED, BTRFS_NOT_FOUND,
    BTRFS_NOT_DIRECTORY, BTRFS_IS_DIRECTORY, BTRFS_END, BTRFS_BAD_COOKIE
} BtrfsStatus;

typedef struct {
    BtrfsVolume *_Nullable handle;
    uint64_t root, total_bytes;
    uint8_t uuid[16];
    const void *_Nullable label;
    size_t label_len;
} BtrfsInfo;

typedef struct {
    uint64_t size;
    int64_t modified;
    uint32_t mode, uid, gid, nlink;
    bool directory;
} BtrfsMetadata;

typedef struct {
    uint64_t inode;
    const void *_Nullable name;
    size_t name_len;
} BtrfsEntry;

// Fill exactly length bytes synchronously; never retain the buffer. One worker
// calls this function serially per device. Keep the context and function valid
// until close returns or open fails.
typedef bool (*BtrfsRead)(void *_Nonnull context, uint64_t offset,
                          void *_Nonnull buffer, size_t length);

// Out parameters are initialized, exclusive caller storage, valid only on OK.
// The handle owns the returned label and entry names. Copy before close. Reads
// may overlap, but close must run exactly once, after all calls have returned.
BtrfsStatus btrfs_fskit_open(void *_Nonnull context, BtrfsRead _Nonnull read,
                              uint64_t bytes, BtrfsInfo *_Nonnull out);
void btrfs_fskit_close(BtrfsVolume *_Nonnull volume);
BtrfsStatus btrfs_fskit_metadata(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                                  BtrfsMetadata *_Nonnull out);
BtrfsStatus btrfs_fskit_lookup(const BtrfsVolume *_Nonnull volume, uint64_t parent,
                                const void *_Nonnull name, size_t length, uint64_t *_Nonnull out);
BtrfsStatus btrfs_fskit_entry(const BtrfsVolume *_Nonnull volume, uint64_t parent,
                               uint64_t index, bool dots, BtrfsEntry *_Nonnull out);
BtrfsStatus btrfs_fskit_read(const BtrfsVolume *_Nonnull volume, uint64_t inode,
                              uint64_t offset, void *_Nonnull buffer, size_t length,
                              size_t *_Nonnull out);

#endif
