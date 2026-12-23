// SPDX-License-Identifier: GPL-2.0-only
/*
 * Apple T8140/T8142 AOP second-host mailbox transport and PMP supplier helper.
 *
 * On T8140 (MacBook Neo) and T8142 (M5), resident AOP firmware requires a
 * second host mailbox handshake before AFK endpoints announce services, and
 * T8142 may also declare a PMP power-policy supplier. This module provides
 * those helpers to the unified Apple AOP driver (drivers/soc/apple/aop.rs).
 */

#include <linux/completion.h>
#include <linux/device.h>
#include <linux/dma-mapping.h>
#include <linux/err.h>
#include <linux/module.h>
#include <linux/of.h>
#include <linux/of_platform.h>
#include <linux/platform_device.h>
#include <linux/slab.h>
#include <linux/soc/apple/mailbox.h>
#include <linux/workqueue.h>

#define AOP_SECOND_HOST_ENDPOINTS 0x40

struct aop_second_host_hw {
	bool canonical_16byte_address;
};

static const struct aop_second_host_hw aop_sh_t8140_hw = {
	.canonical_16byte_address = false,
};

static const struct aop_second_host_hw aop_sh_t8142_hw = {
	.canonical_16byte_address = true,
};

struct aop_second_host_buffer {
	void *rx;
	void *tx;
	dma_addr_t rx_iova;
	dma_addr_t tx_iova;
	size_t size;
};

struct apple_aop_second_host {
	struct device *dev;
	const struct aop_second_host_hw *hw;
	struct apple_mbox *mbox;
	struct workqueue_struct *wq;
	struct completion ready;
	struct completion pwr_ack;
	struct aop_second_host_buffer buffers[AOP_SECOND_HOST_ENDPOINTS];
	u64 endpoints;
	u16 pwr_state;
	int error;
};

struct aop_second_host_message {
	struct work_struct work;
	struct apple_aop_second_host *sh;
	struct apple_mbox_msg msg;
};

static int aop_sh_send(struct apple_aop_second_host *s, u8 ep, u64 value)
{
	struct apple_mbox_msg msg = { .msg0 = value, .msg1 = ep };

	dma_wmb();
	return apple_mbox_send(s->mbox, msg, false);
}

static int aop_sh_allocate(struct apple_aop_second_host *s, u8 ep, size_t size)
{
	struct aop_second_host_buffer *b = &s->buffers[ep];
	u64 rx, tx;
	int error;

	if (!size || size > 0x10000 || size % 1024 || b->size)
		return -EINVAL;
	b->size = size;
	b->rx = dma_alloc_coherent(s->dev, size, &b->rx_iova, GFP_KERNEL);
	b->tx = dma_alloc_coherent(s->dev, size, &b->tx_iova, GFP_KERNEL);
	if (!b->rx || !b->tx)
		return -ENOMEM;
	if ((b->rx_iova >> 36) != 0x20 || (b->tx_iova >> 36) != 0x20)
		return -ERANGE;

	if (s->hw->canonical_16byte_address) {
		/* T8142 addresses queues in 16-byte units. */
		rx = b->rx_iova >> 4;
		tx = b->tx_iova >> 4;
	} else {
		/* T8140 uses a 36-bit offset plus host window selector. */
		rx = 0x2000000000ULL | (b->rx_iova & GENMASK_ULL(35, 0));
		tx = 0x2000000000ULL | (b->tx_iova & GENMASK_ULL(35, 0));
	}

	dev_dbg(s->dev, "second-host queue ep=%x size=%zx rx=%pad tx=%pad\n",
		ep, size, &b->rx_iova, &b->tx_iova);

	error = aop_sh_send(s, ep, 0x1200ULL << 48);
	if (!error)
		error = aop_sh_send(s, ep, (0x5041ULL << 48) | rx);
	if (!error)
		error = aop_sh_send(s, ep,
				    ((0x5000ULL | (size / 1024)) << 48) | tx);
	return error;
}

static void aop_sh_work(struct work_struct *work)
{
	struct aop_second_host_message *message =
		container_of(work, struct aop_second_host_message, work);
	struct apple_aop_second_host *s = message->sh;
	u64 value = message->msg.msg0;
	u8 ep = message->msg.msg1;
	u16 type = value >> 48;
	int error = 0;

	if (!ep) {
		switch ((value >> 52) & 0xff) {
		case 1: /* HELLO: protocol 12 */
			if ((value & 0xffffffff) != 0xc000c) {
				error = -EPROTO;
				break;
			}
			error = aop_sh_send(s, 0, 0x200000000c000cULL);
			break;
		case 8: /* Echo endpoint map */
			if (((value >> 32) & 7) > 1) {
				error = -EPROTO;
				break;
			}
			s->endpoints |= (value & 0xffffffffULL) <<
					(32 * ((value >> 32) & 7));
			error = aop_sh_send(s, 0, value);
			if (!error && (value & BIT_ULL(51)))
				error = aop_sh_send(s, 0, 0xb0000000000220ULL);
			break;
		case 0xb:
			s->pwr_state = value & 0xffff;
			complete(&s->pwr_ack);
			if (s->pwr_state == 0x20)
				complete(&s->ready);
			else if (s->pwr_state != 0x201)
				error = -EPROTO;
			break;
		default:
			error = -EPROTO;
			break;
		}
	} else if (ep < AOP_SECOND_HOST_ENDPOINTS &&
		   (s->endpoints & BIT_ULL(ep))) {
		switch (type) {
		case 0x1200:
			error = aop_sh_allocate(s, ep, value & 0xffffffff);
			break;
		case 0x2000:
			dma_rmb();
			error = aop_sh_send(s, ep, 0x4000ULL << 48);
			break;
		default:
			error = -EPROTO;
			break;
		}
	} else {
		error = -EPROTO;
	}

	if (error) {
		s->error = error;
		dev_err(s->dev, "second-host error %d ep=%x value=%016llx\n",
			error, ep, value);
		complete_all(&s->ready);
	}
	kfree(message);
}

static void aop_sh_rx(struct apple_mbox *mbox, struct apple_mbox_msg msg,
		      void *cookie)
{
	struct apple_aop_second_host *s = cookie;
	struct aop_second_host_message *message =
		kzalloc(sizeof(*message), GFP_ATOMIC);

	if (!message) {
		s->error = -ENOMEM;
		complete_all(&s->ready);
		return;
	}
	message->sh = s;
	message->msg = msg;
	INIT_WORK(&message->work, aop_sh_work);
	queue_work(s->wq, &message->work);
}

static void aop_sh_cleanup(void *cookie)
{
	struct apple_aop_second_host *s = cookie;
	int i;

	apple_mbox_stop(s->mbox);
	destroy_workqueue(s->wq);
	for (i = 0; i < AOP_SECOND_HOST_ENDPOINTS; i++) {
		struct aop_second_host_buffer *b = &s->buffers[i];

		if (b->rx)
			dma_free_coherent(s->dev, b->size, b->rx, b->rx_iova);
		if (b->tx)
			dma_free_coherent(s->dev, b->size, b->tx, b->tx_iova);
	}
}

int apple_aop_link_pmp(struct device *dev);
struct apple_aop_second_host *apple_aop_second_host_get(struct device *dev);
int apple_aop_second_host_wait(struct apple_aop_second_host *s);
int apple_aop_second_host_suspend(struct apple_aop_second_host *s);
int apple_aop_second_host_resume(struct apple_aop_second_host *s);

int apple_aop_link_pmp(struct device *dev)
{
	struct device_node *pmp;
	struct platform_device *supplier;
	struct device_link *link;

	pmp = of_parse_phandle(dev->of_node, "apple,pmp", 0);
	if (!pmp)
		return 0;

	supplier = of_find_device_by_node(pmp);
	of_node_put(pmp);
	if (!supplier)
		return -EPROBE_DEFER;

	if (!device_is_bound(&supplier->dev)) {
		put_device(&supplier->dev);
		return -EPROBE_DEFER;
	}

	link = device_link_add(dev, &supplier->dev, DL_FLAG_AUTOREMOVE_CONSUMER);
	put_device(&supplier->dev);
	return link ? 0 : -ENOMEM;
}
EXPORT_SYMBOL_GPL(apple_aop_link_pmp);

struct apple_aop_second_host *apple_aop_second_host_get(struct device *dev)
{
	struct device_node *node;
	struct platform_device *pdev;
	struct apple_aop_second_host *s;

	node = of_parse_phandle(dev->of_node, "apple,second-host", 0);
	if (!node)
		return NULL;

	pdev = of_find_device_by_node(node);
	of_node_put(node);
	if (!pdev)
		return ERR_PTR(-EPROBE_DEFER);

	s = platform_get_drvdata(pdev);
	if (s && !device_link_add(dev, &pdev->dev, DL_FLAG_AUTOREMOVE_CONSUMER))
		s = ERR_PTR(-ENOMEM);
	put_device(&pdev->dev);
	return s ?: ERR_PTR(-EPROBE_DEFER);
}
EXPORT_SYMBOL_GPL(apple_aop_second_host_get);

int apple_aop_second_host_wait(struct apple_aop_second_host *s)
{
	if (!s)
		return 0;
	if (!wait_for_completion_timeout(&s->ready, msecs_to_jiffies(5000)))
		return -ETIMEDOUT;
	return s->error;
}
EXPORT_SYMBOL_GPL(apple_aop_second_host_wait);

static int aop_sh_probe(struct platform_device *pdev)
{
	struct apple_aop_second_host *s;
	int error;

	s = devm_kzalloc(&pdev->dev, sizeof(*s), GFP_KERNEL);
	if (!s)
		return -ENOMEM;

	s->dev = &pdev->dev;
	s->hw = of_device_get_match_data(s->dev);
	if (!s->hw)
		return -ENODEV;

	init_completion(&s->ready);
	init_completion(&s->pwr_ack);
	error = dma_set_mask_and_coherent(s->dev, DMA_BIT_MASK(42));
	if (error)
		return error;

	s->mbox = apple_mbox_get_byname(s->dev, "mbox");
	if (IS_ERR(s->mbox))
		return PTR_ERR(s->mbox);

	s->wq = alloc_ordered_workqueue("apple-aop-second-host", WQ_MEM_RECLAIM);
	if (!s->wq)
		return -ENOMEM;

	s->mbox->rx = aop_sh_rx;
	s->mbox->cookie = s;

	error = devm_add_action_or_reset(s->dev, aop_sh_cleanup, s);
	if (error)
		return error;

	error = apple_mbox_start(s->mbox);
	if (error)
		return error;

	platform_set_drvdata(pdev, s);
	dev_info(s->dev, "AOP second-host transport ready\n");
	return 0;
}

int apple_aop_second_host_suspend(struct apple_aop_second_host *s)
{
	int error;

	if (!s)
		return 0;

	reinit_completion(&s->pwr_ack);
	error = aop_sh_send(s, 0, 0x00b0000000000201ULL);
	if (!error &&
	    !wait_for_completion_timeout(&s->pwr_ack, msecs_to_jiffies(1000))) {
		dev_warn(s->dev, "second-host suspend AP idle ACK timed out\n");
		error = -ETIMEDOUT;
	}
	apple_mbox_stop(s->mbox);
	flush_workqueue(s->wq);
	return error;
}
EXPORT_SYMBOL_GPL(apple_aop_second_host_suspend);

int apple_aop_second_host_resume(struct apple_aop_second_host *s)
{
	int error;

	if (!s)
		return 0;

	error = apple_mbox_start(s->mbox);
	if (error)
		return error;

	reinit_completion(&s->pwr_ack);
	error = aop_sh_send(s, 0, 0x00b0000000000220ULL);
	if (!error &&
	    !wait_for_completion_timeout(&s->pwr_ack, msecs_to_jiffies(1000))) {
		dev_warn(s->dev, "second-host resume AP wake ACK timed out\n");
		return -ETIMEDOUT;
	}
	return error;
}
EXPORT_SYMBOL_GPL(apple_aop_second_host_resume);

static const struct of_device_id aop_sh_of_match[] = {
	{ .compatible = "apple,t6050-aop-second-host", .data = &aop_sh_t8142_hw },
	{ .compatible = "apple,t8142-aop-second-host", .data = &aop_sh_t8142_hw },
	{ .compatible = "apple,t8140-aop-second-host", .data = &aop_sh_t8140_hw },
	{ .compatible = "apple,t8140-neo-aop-second-host", .data = &aop_sh_t8140_hw },
	{}
};
MODULE_DEVICE_TABLE(of, aop_sh_of_match);

static struct platform_driver aop_sh_driver = {
	.probe = aop_sh_probe,
	.driver = {
		.name = "apple-aop-second-host",
		.of_match_table = aop_sh_of_match,
	},
};
module_platform_driver(aop_sh_driver);

MODULE_DESCRIPTION("Apple AOP second-host mailbox transport");
MODULE_LICENSE("GPL");
