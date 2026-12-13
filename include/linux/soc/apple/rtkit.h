/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
/*
 * Apple RTKit IPC Library
 * Copyright (C) The Asahi Linux Contributors
 *
 * Apple's SoCs come with various co-processors running their RTKit operating
 * system. This protocol library is used by client drivers to use the
 * features provided by them.
 */
#ifndef _LINUX_APPLE_RTKIT_H_
#define _LINUX_APPLE_RTKIT_H_

#include <linux/device.h>
#include <linux/types.h>
#include <linux/mailbox_client.h>

/*
 * Struct to represent implementation-specific RTKit operations.
 *
 * @buffer:    Shared memory buffer allocated inside normal RAM.
 * @iomem:     Shared memory buffer controlled by the co-processors.
 * @size:      Size of the shared memory buffer.
 * @iova:      Device VA of shared memory buffer.
 * @is_mapped: Shared memory buffer is managed by the co-processor.
 * @private:   Private data pointer for the parent driver.
 */

struct apple_rtkit_shmem {
	void *buffer;
	void __iomem *iomem;
	size_t size;
	dma_addr_t iova;
	bool is_mapped;
	void *private;
};

/**
 * enum apple_rtkit_quirks - opt-in system endpoint protocol variants
 * @APPLE_RTKIT_QUIRK_EARLY_CRASHLOG: Start the crashlog endpoint before
 *     acknowledging its endpoint map, acknowledge firmware-owned crash buffers,
 *     and wait for the buffer exchange before requesting AP power on.
 * @APPLE_RTKIT_QUIRK_OSLOG_NO_SIZE: Omit the size field from replies allocating
 *     an oslog buffer; the reply contains only the type and page address.
 *
 * Clients select these at initialization. Zero preserves the default protocol.
 */
/* OSLOG_ACK: Echo cursor notifications before entering AP idle. */
enum apple_rtkit_quirks {
	APPLE_RTKIT_QUIRK_EARLY_CRASHLOG = 1U << 0,
	APPLE_RTKIT_QUIRK_OSLOG_NO_SIZE = 1U << 1,
	APPLE_RTKIT_QUIRK_OSLOG_ACK = 1U << 2,
};

/*
 * Struct to represent implementation-specific RTKit operations.
 *
 * @quirks:        System endpoint protocol variants, fixed for this instance.
 * @crashed:       Called when the co-processor has crashed. Runs in process
 *                 context.
 * @recv_message:  Function called when a message from RTKit is received
 *                 on a non-system endpoint. Called from a worker thread.
 * @recv_message_early:
 *                 Like recv_message, but called from atomic context. It
 *                 should return true if it handled the message. If it
 *                 returns false, the message will be passed on to the
 *                 worker thread.
 * @shmem_setup:   Setup shared memory buffer. If bfr.is_iomem is true the
 *                 buffer is managed by the co-processor and needs to be mapped.
 *                 Otherwise the buffer is managed by Linux and needs to be
 *                 allocated. If not specified dma_alloc_coherent is used.
 *                 Called in process context.
 * @shmem_destroy: Undo the shared memory buffer setup in shmem_setup. If not
 *                 specified dma_free_coherent is used. Called in process
 *                 context.
 */
struct apple_rtkit_ops {
	u32 quirks;
	void (*crashed)(void *cookie, const void *crashlog, size_t crashlog_size);
	void (*recv_message)(void *cookie, u8 endpoint, u64 message);
	bool (*recv_message_early)(void *cookie, u8 endpoint, u64 message);
	int (*shmem_setup)(void *cookie, struct apple_rtkit_shmem *bfr);
	void (*shmem_destroy)(void *cookie, struct apple_rtkit_shmem *bfr);
};

struct apple_rtkit;

/*
 * Initializes the internal state required to handle RTKit. This
 * should usually be called within _probe.
 *
 * @dev:         Pointer to the device node this coprocessor is associated with
 * @cookie:      opaque cookie passed to all functions defined in rtkit_ops
 * @mbox_name:   mailbox name used to communicate with the co-processor
 * @mbox_idx:    mailbox index to be used if mbox_name is NULL
 * @ops:         pointer to rtkit_ops to be used for this co-processor
 */
struct apple_rtkit *devm_apple_rtkit_init(struct device *dev, void *cookie,
					  const char *mbox_name, int mbox_idx,
					  const struct apple_rtkit_ops *ops);
/*
 * Frees internal RTKit state allocated by devm_apple_rtkit_init().
 *
 * @dev:	Pointer to the device node this coprocessor is assocated with
 * @rtk:	Internal RTKit state initialized by devm_apple_rtkit_init()
 */
void devm_apple_rtkit_free(struct device *dev, struct apple_rtkit *rtk);

/*
 * Non-devm version of devm_apple_rtkit_init. Must be freed with
 * apple_rtkit_free.
 *
 * @dev:         Pointer to the device node this coprocessor is associated with
 * @cookie:      opaque cookie passed to all functions defined in rtkit_ops
 * @mbox_name:   mailbox name used to communicate with the co-processor
 * @mbox_idx:    mailbox index to be used if mbox_name is NULL
 * @ops:         pointer to rtkit_ops to be used for this co-processor
 */
struct apple_rtkit *apple_rtkit_init(struct device *dev, void *cookie,
					  const char *mbox_name, int mbox_idx,
					  const struct apple_rtkit_ops *ops);

/*
 * Free an instance of apple_rtkit.
 */
void apple_rtkit_free(struct apple_rtkit *rtk);

/*
 * Reinitialize internal structures. Must only be called with the co-processor
 * is held in reset.
 */
int apple_rtkit_reinit(struct apple_rtkit *rtk);

/* Per-instance compatibility APIs retained for the original M4 PMP clients. */
void apple_rtkit_set_boot_ap_power(struct apple_rtkit *rtk, bool enable);
void apple_rtkit_set_early_crashlog(struct apple_rtkit *rtk);
int apple_rtkit_adopt_running(struct apple_rtkit *rtk, const u8 *endpoints,
			      size_t n_endpoints);
int apple_rtkit_reuse_syslog_buffer(struct apple_rtkit *rtk, dma_addr_t iova,
				    size_t size, size_t n_entries,
				    size_t msg_size);
int apple_rtkit_reuse_crashlog_buffer(struct apple_rtkit *rtk,
				      dma_addr_t iova, size_t size);

/*
 * Handle RTKit's boot process. Should be called after the CPU of the
 * co-processor has been started.
 */
int apple_rtkit_boot(struct apple_rtkit *rtk);

/*
 * Quiesce the co-processor.
 */
int apple_rtkit_quiesce(struct apple_rtkit *rtk);

/*
 * Wake the co-processor up from hibernation mode.
 */
int apple_rtkit_wake(struct apple_rtkit *rtk);

/*
 * Shutdown the co-processor
 */
int apple_rtkit_shutdown(struct apple_rtkit *rtk);

/*
 * Put the co-processor into the lowest power state. Note that it usually
 * is not possible to recover from this state without a full SoC reset.
 */

int apple_rtkit_poweroff(struct apple_rtkit *rtk);

/*
 * Put the co-processor into idle mode
 */
int apple_rtkit_idle(struct apple_rtkit *rtk);
int apple_rtkit_idle_ap(struct apple_rtkit *rtk);
int apple_rtkit_idle_iop(struct apple_rtkit *rtk);
void apple_rtkit_power_state(struct apple_rtkit *rtk, u32 *ap, u32 *iop);

/* Park an acknowledged IDLE transport without freeing endpoint/buffer state. */
int apple_rtkit_park(struct apple_rtkit *rtk);
/* Rearm with CPU stopped, then wait for firmware Hello after RUN. */
int apple_rtkit_rearm_retained(struct apple_rtkit *rtk);
int apple_rtkit_boot_retained(struct apple_rtkit *rtk);
/**
 * apple_rtkit_idle_with_peer() - idle a shared IOP after its other AP link
 * @rtk: RTKit instance
 * @idle_peer: callback after this AP is idle and before the IOP is idled
 * @cookie: callback data
 *
 * Return: zero on success or a negative error.
 */
int apple_rtkit_idle_with_peer(struct apple_rtkit *rtk,
			       int (*idle_peer)(void *cookie), void *cookie);
/**
 * apple_rtkit_suspend_retained() - finish idle and stop the receive FIFO
 * @rtk: instance whose AP and IOP have acknowledged retained idle
 *
 * The client may gate the CPU only after this returns successfully.
 * Return: zero on success or a negative error.
 */
int apple_rtkit_suspend_retained(struct apple_rtkit *rtk);
/**
 * apple_rtkit_prepare_retained_resume() - prepare an existing RTKit session
 * @rtk: idle instance with a stopped coprocessor CPU
 *
 * Retains all endpoint buffers. The client restarts its CPU afterwards and
 * calls apple_rtkit_boot() to complete the retained handshake.
 * Return: zero on success or a negative error.
 */
int apple_rtkit_prepare_retained_resume(struct apple_rtkit *rtk);

/*
 * Checks if RTKit is running and ready to handle messages.
 */
bool apple_rtkit_is_running(struct apple_rtkit *rtk);

/*
 * Checks if RTKit has crashed.
 */
bool apple_rtkit_is_crashed(struct apple_rtkit *rtk);

/*
 * Starts an endpoint. Must be called after boot but before any messages can be
 * sent or received from that endpoint.
 */
int apple_rtkit_start_ep(struct apple_rtkit *rtk, u8 endpoint);

/* Start a client-known application endpoint omitted by the firmware epmap. */
int apple_rtkit_start_ep_implicit(struct apple_rtkit *rtk, u8 endpoint);

/*
 * Send a message to the given endpoint.
 *
 * @rtk:            RTKit reference
 * @ep:             target endpoint
 * @message:        message to be sent
 * @completeion:    will be completed once the message has been submitted
 *                  to the hardware FIFO. Can be NULL.
 * @atomic:         if set to true this function can be called from atomic
 *                  context.
 */
int apple_rtkit_send_message(struct apple_rtkit *rtk, u8 ep, u64 message,
			     struct completion *completion, bool atomic);

/*
 * Process incoming messages in atomic context.
 * This only guarantees that messages arrive as far as the recv_message_early
 * callback; drivers expecting to handle incoming messages synchronously
 * by calling this function must do it that way.
 * Will return 1 if some data was processed, 0 if none was, or a
 * negative error code on failure.
 *
 * @rtk:            RTKit reference
 */
int apple_rtkit_poll(struct apple_rtkit *rtk);

/*
 * Checks if an endpoint with a given index exists
 *
 * @rtk:            RTKit reference
 * @ep:             endpoint to check for
 */
bool apple_rtkit_has_endpoint(struct apple_rtkit *rtk, u8 ep);

#endif /* _LINUX_APPLE_RTKIT_H_ */
