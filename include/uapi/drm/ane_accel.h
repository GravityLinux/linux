/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
/*
 * Apple Neural Engine userspace interface.
 * Copyright 2026 The Gravity Linux Contributors
 *
 * All offsets, lengths and pointers are fixed-width. Reserved fields must be
 * zero. Query execution support before uploading a program.
 */
#ifndef _UAPI_ANE_ACCEL_H_
#define _UAPI_ANE_ACCEL_H_

#include "drm.h"

#if defined(__cplusplus)
extern "C" {
#endif

#define DRM_ANE_GET_INFO       0x00
#define DRM_ANE_BO_CREATE      0x01
#define DRM_ANE_BO_MMAP_OFFSET 0x02
#define DRM_ANE_PROGRAM_UPLOAD 0x03
#define DRM_ANE_PROGRAM_DESTROY 0x04
#define DRM_ANE_SUBMIT 0x05

#define DRM_ANE_FEATURE_SUBMIT (1ULL << 0)
#define DRM_ANE_RESULT_TIMING_VALID (1U << 0)

/**
 * struct drm_ane_get_info - Query the ANE and its capabilities.
 *
 * This struct is returned by DRM_IOCTL_ANE_GET_INFO.
 */
struct drm_ane_get_info {
	/** @flags: MBZ */
	__u32 flags;

	/** @reserved: MBZ */
	__u32 reserved;

	/** @chip_id: Apple SoC identifier */
	__u32 chip_id;

	/** @binding_count: Number of external resource slots, or zero if unknown */
	__u32 binding_count;

	/** @features: Bitmask of DRM_ANE_FEATURE_* values */
	__u64 features;

	/** @max_bo_size: Largest supported buffer object in bytes */
	__u64 max_bo_size;

	/** @num_dies: Number of dies in the SoC, or zero if unknown */
	__u32 num_dies;

	/**
	 * @num_engines_total: Number of Neural Engine blocks represented by this
	 * device across all dies, or zero if unknown
	 */
	__u32 num_engines_total;

	/**
	 * @num_cores_total: Number of active ANE compute cores represented by
	 * this device across all engines, or zero if unknown
	 */
	__u32 num_cores_total;

	/** @reserved_topology: MBZ */
	__u32 reserved_topology;

	/** @reserved2: MBZ */
	__u64 reserved2[2];
};

/**
 * struct drm_ane_bo_create - Allocate a reusable, mmap-able tensor buffer.
 *
 * This struct is used by DRM_IOCTL_ANE_BO_CREATE.
 */
struct drm_ane_bo_create {
	/** @size: Requested size in bytes, rounded up to a page on output */
	__u64 size;

	/** @flags: MBZ */
	__u32 flags;

	/** @handle: Returned GEM handle (MBZ on input) */
	__u32 handle;
};

/**
 * struct drm_ane_bo_mmap_offset - Get a BO's mmap offset.
 *
 * This struct is used by DRM_IOCTL_ANE_BO_MMAP_OFFSET.
 */
struct drm_ane_bo_mmap_offset {
	/** @handle: GEM handle owned by the calling file */
	__u32 handle;

	/** @flags: MBZ */
	__u32 flags;

	/** @offset: Returned byte offset for mmap on the accelerator file */
	__u64 offset;
};

/**
 * struct drm_ane_program_upload - Copy and validate immutable task text.
 *
 * This struct is used by DRM_IOCTL_ANE_PROGRAM_UPLOAD.
 */
struct drm_ane_program_upload {
	/** @data: Userspace pointer to native task text for the accelerator */
	__u64 data;

	/** @size: Size of task text in bytes */
	__u64 size;

	/** @reserved: MBZ */
	__u32 reserved;

	/** @handle: Returned file-local program handle (MBZ on input) */
	__u32 handle;

	/** @flags: MBZ */
	__u64 flags;
};

/**
 * struct drm_ane_program_destroy - Release a program handle.
 *
 * This struct is used by DRM_IOCTL_ANE_PROGRAM_DESTROY.
 */
struct drm_ane_program_destroy {
	/** @handle: File-local program handle retained by already queued jobs */
	__u32 handle;

	/** @flags: MBZ */
	__u32 flags;
};

/**
 * struct drm_ane_binding - Bind one program resource to a GEM range.
 *
 * DRM_IOCTL_ANE_SUBMIT takes an array of these records.
 */
struct drm_ane_binding {
	/** @resource: External resource ID used by the program */
	__u32 resource;

	/** @handle: File-local GEM handle */
	__u32 handle;

	/** @offset: Byte offset in the GEM object */
	__u64 offset;

	/** @length: Usable length in bytes starting at @offset */
	__u64 length;
};

/**
 * struct drm_ane_sync - Binary or timeline synchronization point.
 *
 * DRM_IOCTL_ANE_SUBMIT uses these records for dependencies and
 * completion signals.
 */
struct drm_ane_sync {
	/** @handle: File-local DRM syncobj handle */
	__u32 handle;

	/** @flags: MBZ */
	__u32 flags;

	/** @point: Timeline point, or zero for a binary syncobj */
	__u64 point;
};

/**
 * struct drm_ane_result - Completion published before output fences signal.
 *
 * The driver writes this record to the GEM object supplied to
 * DRM_IOCTL_ANE_SUBMIT.
 */
struct drm_ane_result {
	/** @status: Zero on success or a negative Linux errno */
	__s32 status;

	/** @flags: Bitmask of DRM_ANE_RESULT_* values */
	__u32 flags;

	/** @elapsed_ns: Elapsed firmware time in nanoseconds when valid */
	__u64 elapsed_ns;

	/** @reserved: Always zero */
	__u64 reserved[2];
};

/**
 * struct drm_ane_submit - Queue one job on the file's ordered stream.
 *
 * This struct is used by DRM_IOCTL_ANE_SUBMIT.
 */
struct drm_ane_submit {
	/**
	 * @bindings: Userspace pointer to @binding_count
	 * drm_ane_binding entries
	 */
	__u64 bindings;

	/** @in_syncs: Userspace pointer to @in_sync_count drm_ane_sync entries */
	__u64 in_syncs;

	/** @out_syncs: Userspace pointer to @out_sync_count drm_ane_sync entries */
	__u64 out_syncs;

	/**
	 * @result_offset: Eight-byte aligned byte offset in the result
	 * GEM object
	 */
	__u64 result_offset;

	/** @program: Uploaded program handle */
	__u32 program;

	/** @binding_count: Number of entries in @bindings */
	__u32 binding_count;

	/** @in_sync_count: Number of explicit dependencies */
	__u32 in_sync_count;

	/** @out_sync_count: Number of completion signals (at least one) */
	__u32 out_sync_count;

	/** @result_handle: GEM handle for one drm_ane_result */
	__u32 result_handle;

	/** @flags: MBZ */
	__u32 flags;
};

/* Enumerators let bindgen evaluate ioctl numbers containing sizeof(). */
enum {
	DRM_IOCTL_ANE_GET_INFO =
		DRM_IOWR(DRM_COMMAND_BASE + DRM_ANE_GET_INFO, struct drm_ane_get_info),
	DRM_IOCTL_ANE_BO_CREATE =
		DRM_IOWR(DRM_COMMAND_BASE + DRM_ANE_BO_CREATE, struct drm_ane_bo_create),
	DRM_IOCTL_ANE_BO_MMAP_OFFSET =
		DRM_IOWR(DRM_COMMAND_BASE + DRM_ANE_BO_MMAP_OFFSET,
			 struct drm_ane_bo_mmap_offset),
	DRM_IOCTL_ANE_PROGRAM_UPLOAD =
		DRM_IOWR(DRM_COMMAND_BASE + DRM_ANE_PROGRAM_UPLOAD,
			 struct drm_ane_program_upload),
	DRM_IOCTL_ANE_PROGRAM_DESTROY =
		DRM_IOW(DRM_COMMAND_BASE + DRM_ANE_PROGRAM_DESTROY,
			struct drm_ane_program_destroy),
	DRM_IOCTL_ANE_SUBMIT =
		DRM_IOW(DRM_COMMAND_BASE + DRM_ANE_SUBMIT, struct drm_ane_submit),
};

#if defined(__cplusplus)
}
#endif
#endif
