// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* One permanently wired display engine per Type-C output. */
#include <linux/debugfs.h>
#include <linux/gpio/consumer.h>
#include <linux/list.h>
#include <linux/module.h>
#include <linux/of_platform.h>
#include <linux/seq_file.h>
#include <linux/suspend.h>
#include <linux/usb/typec_dp.h>
#include "dcp.h"
#include "retirement.h"

struct apple_fixed_dp {
	struct device *dev;
	struct list_head node;
	struct platform_device *engine;
	struct apple_dcp *dcp;
	struct phy *phy;
	struct mux_control *xbar;
	struct typec_mux_dev *mux;
	struct dentry *debugfs;
	spinlock_t lock;
	struct work_struct work;
	bool hpd, irq, active_hpd, reported;
	u32 sequence, target, source;
	unsigned long bound_at;
	unsigned long mode, active_mode;
	int error;
};

static DEFINE_MUTEX(display_lifecycle_lock);
static LIST_HEAD(fixed_ports);
static LIST_HEAD(floating_engines);
static LIST_HEAD(floating_ports);
static bool display_sleeping;

struct apple_floating_dp;

struct apple_dp_engine {
	struct list_head node;
	struct platform_device *pdev;
	struct apple_dcp *dcp;
	u32 source;
	struct apple_floating_dp *owner;
	bool ever_bound;
	u32 last_target;
	unsigned int refcount;
};

struct apple_floating_dp {
	struct device *dev;
	struct list_head node;
	struct phy *phy;
	struct mux_control *xbar;
	struct typec_mux_dev *mux;
	struct dentry *debugfs;
	spinlock_t lock;
	struct delayed_work work;
	struct apple_dp_engine **candidates;
	unsigned int num_candidates;
	struct platform_device **shared_engines;
	unsigned int num_shared_engines;
	u32 max_active_displays;
	struct apple_dp_engine *engine;
	bool phy_active, xbar_active;
	bool hpd, irq, active_hpd, reported;
	u32 sequence, target;
	unsigned long bound_at, mode, active_mode;
	unsigned int enolink_retries;
	int error;
};

void dcp_lifecycle_lock(void) { mutex_lock(&display_lifecycle_lock); }
void dcp_lifecycle_unlock(void) { mutex_unlock(&display_lifecycle_lock); }
bool dcp_lifecycle_sleeping(void)
{
	lockdep_assert_held(&display_lifecycle_lock);
	return display_sleeping;
}
bool dcp_fixed_dp_hpd(struct apple_dcp *dcp)
{
	return dcp->fixed_dp && READ_ONCE(dcp->fixed_dp->hpd);
}

/* Settle time for a bound port whose controller has not reported a state yet. */
#define FIXED_DP_SETTLE msecs_to_jiffies(2000)

/* Callers hold the lifecycle lock. */
bool dcp_fixed_dp_settled(struct apple_dcp *dcp)
{
	struct apple_fixed_dp *port = dcp->fixed_dp;

	return port && (READ_ONCE(port->reported) ||
			time_after(jiffies, port->bound_at + FIXED_DP_SETTLE));
}

static void fixed_dp_work(struct work_struct *work)
{
	struct apple_fixed_dp *port = container_of(work, struct apple_fixed_dp, work);
	struct apple_dcp *dcp = port->dcp;
	bool hpd, irq;
	u32 sequence;
	unsigned long mode;
	int ret;

	dcp_lifecycle_lock();
	if (display_sleeping || !dcp->typec_routing_ready)
		goto unlock;
	for (;;) {
		spin_lock_irq(&port->lock);
		hpd = port->hpd;
		irq = port->irq;
		port->irq = false;
		sequence = port->sequence;
		mode = port->mode;
		spin_unlock_irq(&port->lock);
		ret = 0;
		if (!hpd) {
			if (dcp->dptxport[0].connected)
				ret = dcp_dptx_disconnect_oob(port->engine, 0);
			if (!ret && port->active_hpd) {
				port->active_hpd = false;
				dcp_retirement_unplug_locked(dcp);
			}
		} else {
			/* The provider and this permanent route stay registered while off. */
			ret = dcp_retirement_restart_locked(dcp);
			if (!ret && dcp->dptxport[0].connected && port->active_mode != mode)
				ret = dcp_dptx_disconnect_oob(port->engine, 0);
			if (!ret) {
				port->active_hpd = true;
				port->active_mode = mode;
				if (!dcp->dptxport[0].connected)
					ret = dcp_dptx_connect_oob(port->engine, 0);
				else if (irq)
					ret = dptxport_hpd_irq(dcp->dptxport[0].service);
			}
		}
		port->error = ret;
		dev_info(port->dev, "fixed DP ATC%u engine=%s HPD=%u IRQ=%u mode=%#lx ret=%d\n",
			 port->target, dev_name(dcp->dev), hpd, irq, mode, ret);
		spin_lock_irq(&port->lock);
		if (sequence == port->sequence) {
			spin_unlock_irq(&port->lock);
			break;
		}
		spin_unlock_irq(&port->lock);
	}
unlock:
	dcp_lifecycle_unlock();
}

static int fixed_dp_set(struct typec_mux_dev *mux, struct typec_mux_state *state)
{
	struct apple_fixed_dp *port = typec_mux_get_drvdata(mux);
	const struct typec_displayport_data *dp = state->data;
	bool hpd = false, irq = false;
	if (state->alt && state->alt->svid == USB_TYPEC_DP_SID && dp &&
	    (state->mode == TYPEC_DP_STATE_C || state->mode == TYPEC_DP_STATE_D ||
	     state->mode == TYPEC_DP_STATE_E)) {
		hpd = !!(dp->status & DP_STATUS_HPD_STATE);
		irq = hpd && !!(dp->status & DP_STATUS_IRQ_HPD);
	}
	spin_lock_irq(&port->lock);
	port->reported = true;
	port->hpd = hpd;
	port->irq |= irq;
	port->mode = state->mode;
	port->sequence++;
	spin_unlock_irq(&port->lock);
	queue_work(system_unbound_wq, &port->work);
	return 0;
}

static void floating_dp_kick_waiters_locked(struct apple_floating_dp *exclude)
{
	struct apple_floating_dp *port;

	lockdep_assert_held(&display_lifecycle_lock);
	if (display_sleeping)
		return;
	list_for_each_entry(port, &floating_ports, node) {
		if (port == exclude)
			continue;
		if (!port->engine && READ_ONCE(port->hpd))
			mod_delayed_work(system_unbound_wq, &port->work, 0);
	}
}

void dcp_typec_kick_waiters_locked(void)
{
	floating_dp_kick_waiters_locked(NULL);
}

void dcp_typec_engine_retired_locked(struct apple_dcp *dcp)
{
	lockdep_assert_held(&display_lifecycle_lock);
	if (dcp_is_floating_dp(dcp))
		dcp_typec_kick_waiters_locked();
}

bool dcp_floating_dp_hpd(struct apple_dcp *dcp)
{
	struct apple_floating_dp *port = READ_ONCE(dcp->floating_port);

	return port && READ_ONCE(port->hpd);
}

/* Callers hold the lifecycle lock. */
bool dcp_floating_dp_settled(struct apple_dcp *dcp)
{
	struct apple_floating_dp *port;
	bool matched = false;

	lockdep_assert_held(&display_lifecycle_lock);
	list_for_each_entry(port, &floating_ports, node) {
		unsigned int i;

		for (i = 0; i < port->num_candidates; i++) {
			if (port->candidates[i]->dcp != dcp)
				continue;
			matched = true;
			if (!READ_ONCE(port->reported) &&
			    !time_after(jiffies, port->bound_at + FIXED_DP_SETTLE))
				return false;
		}
	}
	return matched;
}

void dcp_typec_set_ready(struct apple_dcp *dcp, bool ready)
{
	dcp_lifecycle_lock();
	dcp->typec_routing_ready = ready;
	if (ready)
		dcp_retirement_ready_locked(dcp);
	if (dcp->fixed_dp)
		queue_work(system_unbound_wq, &dcp->fixed_dp->work);
	if (dcp->floating_port)
		mod_delayed_work(system_unbound_wq, &dcp->floating_port->work, 0);
	else if (ready && dcp_is_floating_dp(dcp))
		dcp_typec_kick_waiters_locked();
	dcp_lifecycle_unlock();
}

static int fixed_dp_show(struct seq_file *m, void *data)
{
	struct apple_fixed_dp *port = m->private;
	dcp_lifecycle_lock();
	seq_printf(m, "engine=%s atc=%u source=%u static=1 ready=%u hpd=%u irq=%u mode=%#lx connected=%u last_lanes=%u last_rate_Mbps=%u error=%d\n",
		dev_name(port->dcp->dev), port->target, port->source,
		port->dcp->typec_routing_ready, READ_ONCE(port->hpd),
		READ_ONCE(port->irq), READ_ONCE(port->mode),
		port->dcp->dptxport[0].connected,
		port->dcp->dptxport[0].lane_count,
		port->dcp->dptxport[0].phy_ops.dp.link_rate, port->error);
	dcp_lifecycle_unlock();
	return 0;
}
DEFINE_SHOW_ATTRIBUTE(fixed_dp);

static void fixed_dp_stop(void *data)
{
	struct apple_fixed_dp *port = data;
	typec_mux_unregister(port->mux);
	dcp_lifecycle_lock();
	list_del(&port->node);
	port->dcp->fixed_dp = NULL;
	dcp_lifecycle_unlock();
	cancel_work_sync(&port->work);
	debugfs_remove_recursive(port->debugfs);
	mux_control_deselect(port->xbar);
	phy_power_off(port->phy);
	phy_exit(port->phy);
	port->dcp->phy = NULL;
	put_device(&port->engine->dev);
}

static int fixed_dp_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct apple_fixed_dp *port;
	struct device_node *np;
	struct typec_mux_desc desc = {};
	char name[32];
	int ret;

	port = devm_kzalloc(dev, sizeof(*port), GFP_KERNEL);
	if (!port)
		return -ENOMEM;
	port->dev = dev;
	spin_lock_init(&port->lock);
	INIT_WORK(&port->work, fixed_dp_work);
	if (of_property_read_u32(dev->of_node, "apple,atc-index", &port->target) ||
	    of_property_read_u32(dev->of_node, "mux-index", &port->source))
		return -EINVAL;
	port->phy = devm_phy_get(dev, "dp-phy");
	if (IS_ERR(port->phy))
		return dev_err_probe(dev, PTR_ERR(port->phy), "Missing fixed DP PHY\n");
	port->xbar = devm_mux_control_get(dev, "dp-xbar");
	if (IS_ERR(port->xbar))
		return dev_err_probe(dev, PTR_ERR(port->xbar), "Missing fixed crossbar\n");
	np = of_parse_phandle(dev->of_node, "apple,display-engine", 0);
	port->engine = of_find_device_by_node(np);
	of_node_put(np);
	if (!port->engine)
		return -EPROBE_DEFER;
	port->dcp = platform_get_drvdata(port->engine);
	/* drvdata is published early; wait until probe stops assigning PHY state. */
	if (!port->dcp || !device_is_bound(&port->engine->dev)) {
		ret = -EPROBE_DEFER;
		goto put_engine;
	}
	if (!device_link_add(dev, &port->engine->dev, DL_FLAG_AUTOREMOVE_CONSUMER)) {
		ret = -ENOMEM;
		goto put_engine;
	}
	ret = phy_init(port->phy);
	if (ret) goto put_engine;
	ret = phy_power_on(port->phy);
	if (ret) goto exit_phy;
	/* Program once, not on HPD. No engine or port is ever reassigned. */
	ret = mux_control_select(port->xbar, port->source);
	if (ret) goto power_off;
	dcp_lifecycle_lock();
	if (port->dcp->fixed_dp || port->dcp->phy) {
		ret = -EBUSY;
		dcp_lifecycle_unlock();
		goto deselect;
	}
	port->bound_at = jiffies;
	port->dcp->fixed_dp = port;
	port->dcp->phy = port->phy;
	port->dcp->dptx_phy = port->target;
	list_add_tail(&port->node, &fixed_ports);
	dcp_lifecycle_unlock();
	desc.fwnode = dev_fwnode(dev);
	desc.set = fixed_dp_set;
	desc.drvdata = port;
	port->mux = typec_mux_register(dev, &desc);
	if (IS_ERR(port->mux)) {
		ret = PTR_ERR(port->mux);
		dcp_lifecycle_lock();
		list_del(&port->node);
		port->dcp->fixed_dp = NULL;
		port->dcp->phy = NULL;
		dcp_lifecycle_unlock();
		goto deselect;
	}
	snprintf(name, sizeof(name), "fixed-dp-atc%u", port->target);
	port->debugfs = debugfs_create_dir(name, NULL);
	debugfs_create_file("state", 0400, port->debugfs, port, &fixed_dp_fops);
	dev_info(dev, "Fixed %s source %u to ATC%u\n", dev_name(port->dcp->dev), port->source, port->target);
	queue_work(system_unbound_wq, &port->work);
	return devm_add_action_or_reset(dev, fixed_dp_stop, port);
deselect:
	mux_control_deselect(port->xbar);
power_off:
	phy_power_off(port->phy);
exit_phy:
	phy_exit(port->phy);
put_engine:
	put_device(&port->engine->dev);
	return ret;
}

static const struct of_device_id fixed_dp_match[] = {
	{ .compatible = "apple,t8142-fixed-dp" },
	{ .compatible = "apple,t8132-fixed-dp" },
	{}
};
MODULE_DEVICE_TABLE(of, fixed_dp_match);
static struct platform_driver fixed_dp_driver = {
	.probe = fixed_dp_probe,
	.driver = { .name = "apple-fixed-dp", .of_match_table = fixed_dp_match },
};

/* --------------------------------------------------------------------------
 * Dynamic free-floating dcpext pool for Type-C DisplayPort Alt-Mode outputs.
 *
 * Multiple Type-C ports share a pool of external DCP engines (each with its
 * own crossbar UFP mux-index). On HPD high a port claims an available engine,
 * routes its crossbar to that engine's source index, wakes the engine if
 * retired, and binds DPTX to the port's ATC PHY target index. On HPD low the
 * engine is disconnected, detached, returned to the pool for retirement, and
 * any waiting plugged-in port is kicked.
 */

static struct apple_dp_engine *floating_engine_get_locked(struct platform_device *pdev,
							  struct apple_dcp *dcp, u32 source)
{
	struct apple_dp_engine *eng;

	lockdep_assert_held(&display_lifecycle_lock);
	list_for_each_entry(eng, &floating_engines, node) {
		if (eng->pdev == pdev) {
			eng->refcount++;
			return eng;
		}
	}
	eng = kzalloc(sizeof(*eng), GFP_KERNEL);
	if (!eng)
		return ERR_PTR(-ENOMEM);
	get_device(&pdev->dev);
	eng->pdev = pdev;
	eng->dcp = dcp;
	eng->source = source;
	eng->refcount = 1;
	list_add_tail(&eng->node, &floating_engines);
	return eng;
}

static void floating_engine_put_locked(struct apple_dp_engine *eng)
{
	lockdep_assert_held(&display_lifecycle_lock);
	if (!eng)
		return;
	if (--eng->refcount == 0) {
		list_del(&eng->node);
		put_device(&eng->pdev->dev);
		kfree(eng);
	}
}

static unsigned int floating_count_active_locked(struct apple_floating_dp *port)
{
	struct apple_floating_dp *p;
	unsigned int active = 0;
	unsigned int i;

	lockdep_assert_held(&display_lifecycle_lock);
	list_for_each_entry(p, &floating_ports, node) {
		if (p->engine)
			active++;
	}
	for (i = 0; i < port->num_shared_engines; i++) {
		struct apple_dcp *sdcp = platform_get_drvdata(port->shared_engines[i]);

		if (!sdcp)
			continue;
		if (sdcp->hdmi_hpd) {
			if (gpiod_get_value_cansleep(sdcp->hdmi_hpd) > 0)
				active++;
		} else if (sdcp->dptxport[0].connected) {
			active++;
		}
	}
	return active;
}

static int floating_dp_claim_engine_locked(struct apple_floating_dp *port)
{
	struct apple_dp_engine *best = NULL;
	int best_score = -1;
	bool waiting_retire = false;
	unsigned int i;
	int ret;

	lockdep_assert_held(&display_lifecycle_lock);
	if (port->engine)
		return 0;

	if (port->max_active_displays &&
	    floating_count_active_locked(port) >= port->max_active_displays)
		return -EBUSY;

	for (i = 0; i < port->num_candidates; i++) {
		struct apple_dp_engine *eng = port->candidates[i];
		struct apple_dcp *dcp = eng->dcp;
		int score;

		if (eng->owner || !dcp->typec_routing_ready || dcp->crashed ||
		    dcp_retirement_failed(dcp) || dcp->fixed_dp)
			continue;

		if (eng->ever_bound && eng->last_target == port->target) {
			score = 3;
		} else if (!eng->ever_bound) {
			score = 2;
		} else if (dcp_retirement_is_retired(dcp)) {
			score = 1;
		} else if (dcp->retirement) {
			/*
			 * Engine was previously bound to another ATC port and is
			 * still retiring. Let retirement finish powering it down
			 * before reassigning so firmware starts cleanly.
			 */
			dcp_retirement_unplug_locked(dcp);
			waiting_retire = true;
			continue;
		} else if (!dcp->dptxport[0].connected) {
			score = 0;
		} else {
			continue;
		}

		if (score > best_score) {
			best_score = score;
			best = eng;
		}
	}

	if (!best)
		return waiting_retire ? -EAGAIN : -EBUSY;

	ret = phy_init(port->phy);
	if (ret)
		return ret;
	ret = phy_power_on(port->phy);
	if (ret) {
		phy_exit(port->phy);
		return ret;
	}
	port->phy_active = true;

	ret = mux_control_select(port->xbar, best->source);
	if (ret) {
		phy_power_off(port->phy);
		phy_exit(port->phy);
		port->phy_active = false;
		return ret;
	}
	port->xbar_active = true;

	best->owner = port;
	best->ever_bound = true;
	best->last_target = port->target;
	port->engine = best;
	best->dcp->floating_port = port;
	best->dcp->phy = port->phy;
	best->dcp->dptx_phy = port->target;

	dev_info(port->dev, "floating DP ATC%u claimed %s (xbar source %u)\n",
		 port->target, dev_name(best->dcp->dev), best->source);
	return 0;
}

static int floating_dp_release_engine_locked(struct apple_floating_dp *port)
{
	struct apple_dp_engine *eng = port->engine;
	struct apple_dcp *dcp;
	int ret = 0;

	lockdep_assert_held(&display_lifecycle_lock);
	if (!eng)
		return 0;
	dcp = eng->dcp;

	if (dcp->dptxport[0].connected)
		ret = dcp_dptx_disconnect_oob(eng->pdev, 0);

	if (port->xbar_active) {
		mux_control_deselect(port->xbar);
		port->xbar_active = false;
	}
	if (port->phy_active) {
		phy_power_off(port->phy);
		phy_exit(port->phy);
		port->phy_active = false;
	}

	port->active_hpd = false;
	port->engine = NULL;
	eng->owner = NULL;
	dcp->floating_port = NULL;
	dcp->phy = NULL;

	dev_info(port->dev, "floating DP ATC%u released %s (ret=%d)\n",
		 port->target, dev_name(dcp->dev), ret);
	dcp_retirement_unplug_locked(dcp);
	floating_dp_kick_waiters_locked(port);
	return ret;
}

#define FLOATING_DP_ENOLINK_MAX_RETRIES 8
#define FLOATING_DP_ENOLINK_RETRY_DELAY msecs_to_jiffies(250)

static void floating_dp_work(struct work_struct *work)
{
	struct apple_floating_dp *port = container_of(to_delayed_work(work),
						      struct apple_floating_dp, work);
	bool hpd, irq;
	u32 sequence;
	unsigned long mode;
	int ret;

	dcp_lifecycle_lock();
	if (display_sleeping)
		goto unlock;

	for (;;) {
		spin_lock_irq(&port->lock);
		hpd = port->hpd;
		irq = port->irq;
		port->irq = false;
		sequence = port->sequence;
		mode = port->mode;
		spin_unlock_irq(&port->lock);

		ret = 0;
		if (!hpd) {
			port->enolink_retries = 0;
			ret = floating_dp_release_engine_locked(port);
		} else {
			ret = floating_dp_claim_engine_locked(port);
			if (!ret) {
				struct apple_dp_engine *eng = port->engine;
				struct apple_dcp *dcp = eng->dcp;

				ret = dcp_retirement_restart_locked(dcp);
				if (!ret && dcp->dptxport[0].connected &&
				    port->active_mode != mode)
					ret = dcp_dptx_disconnect_oob(eng->pdev, 0);
				if (!ret) {
					port->active_hpd = true;
					port->active_mode = mode;
					if (!dcp->dptxport[0].connected)
						ret = dcp_dptx_connect_oob(eng->pdev, 0);
					else if (irq)
						ret = dptxport_hpd_irq(dcp->dptxport[0].service);
				}
				if (ret && !dcp->dptxport[0].connected) {
					floating_dp_release_engine_locked(port);
					if (ret == -ENOLINK &&
					    port->enolink_retries < FLOATING_DP_ENOLINK_MAX_RETRIES) {
						port->enolink_retries++;
						mod_delayed_work(system_unbound_wq, &port->work,
								 FLOATING_DP_ENOLINK_RETRY_DELAY);
					}
				} else if (!ret) {
					port->enolink_retries = 0;
				}
			}
		}

		port->error = ret;
		dev_info(port->dev, "floating DP ATC%u engine=%s HPD=%u IRQ=%u mode=%#lx ret=%d\n",
			 port->target,
			 port->engine ? dev_name(port->engine->dcp->dev) : "none",
			 hpd, irq, mode, ret);

		spin_lock_irq(&port->lock);
		if (sequence == port->sequence) {
			spin_unlock_irq(&port->lock);
			break;
		}
		spin_unlock_irq(&port->lock);
	}
unlock:
	dcp_lifecycle_unlock();
}

static int floating_dp_set(struct typec_mux_dev *mux, struct typec_mux_state *state)
{
	struct apple_floating_dp *port = typec_mux_get_drvdata(mux);
	const struct typec_displayport_data *dp = state->data;
	bool hpd = false, irq = false;

	if (state->alt && state->alt->svid == USB_TYPEC_DP_SID && dp &&
	    (state->mode == TYPEC_DP_STATE_C || state->mode == TYPEC_DP_STATE_D ||
	     state->mode == TYPEC_DP_STATE_E)) {
		hpd = !!(dp->status & DP_STATUS_HPD_STATE);
		irq = hpd && !!(dp->status & DP_STATUS_IRQ_HPD);
	}
	spin_lock_irq(&port->lock);
	port->reported = true;
	port->hpd = hpd;
	port->irq |= irq;
	port->mode = state->mode;
	port->sequence++;
	spin_unlock_irq(&port->lock);
	mod_delayed_work(system_unbound_wq, &port->work, 0);
	return 0;
}

static int floating_dp_show(struct seq_file *m, void *data)
{
	struct apple_floating_dp *port = m->private;
	struct apple_dp_engine *eng;

	dcp_lifecycle_lock();
	eng = port->engine;
	seq_printf(m, "target=ATC%u engine=%s source=%u hpd=%u irq=%u mode=%#lx connected=%u lanes=%u rate=%u error=%d\n",
		port->target,
		eng ? dev_name(eng->dcp->dev) : "none",
		eng ? eng->source : 0,
		READ_ONCE(port->hpd), READ_ONCE(port->irq), READ_ONCE(port->mode),
		eng ? eng->dcp->dptxport[0].connected : 0,
		eng ? eng->dcp->dptxport[0].lane_count : 0,
		eng ? eng->dcp->dptxport[0].phy_ops.dp.link_rate : 0,
		port->error);
	dcp_lifecycle_unlock();
	return 0;
}
DEFINE_SHOW_ATTRIBUTE(floating_dp);

static void floating_dp_stop(void *data)
{
	struct apple_floating_dp *port = data;
	unsigned int i;

	typec_mux_unregister(port->mux);
	cancel_delayed_work_sync(&port->work);
	dcp_lifecycle_lock();
	floating_dp_release_engine_locked(port);
	list_del(&port->node);
	for (i = 0; i < port->num_candidates; i++)
		floating_engine_put_locked(port->candidates[i]);
	dcp_lifecycle_unlock();
	debugfs_remove_recursive(port->debugfs);
	for (i = 0; i < port->num_shared_engines; i++)
		put_device(&port->shared_engines[i]->dev);
}

static int floating_dp_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct apple_floating_dp *port;
	struct typec_mux_desc desc = {};
	char name[32];
	int count, shared_count, ret;
	unsigned int i;

	port = devm_kzalloc(dev, sizeof(*port), GFP_KERNEL);
	if (!port)
		return -ENOMEM;
	port->dev = dev;
	spin_lock_init(&port->lock);
	INIT_DELAYED_WORK(&port->work, floating_dp_work);

	if (of_property_read_u32(dev->of_node, "apple,atc-index", &port->target))
		return -EINVAL;
	of_property_read_u32(dev->of_node, "apple,max-active-displays",
			     &port->max_active_displays);

	port->phy = devm_phy_get(dev, "dp-phy");
	if (IS_ERR(port->phy))
		return dev_err_probe(dev, PTR_ERR(port->phy), "Missing floating DP PHY\n");
	port->xbar = devm_mux_control_get(dev, "dp-xbar");
	if (IS_ERR(port->xbar))
		return dev_err_probe(dev, PTR_ERR(port->xbar), "Missing floating crossbar\n");

	count = of_count_phandle_with_args(dev->of_node, "apple,display-engines", NULL);
	if (count <= 0)
		return dev_err_probe(dev, -EINVAL, "Missing apple,display-engines\n");

	port->candidates = devm_kcalloc(dev, count, sizeof(*port->candidates), GFP_KERNEL);
	if (!port->candidates)
		return -ENOMEM;

	for (i = 0; i < count; i++) {
		struct device_node *np = of_parse_phandle(dev->of_node, "apple,display-engines", i);
		struct platform_device *eng_pdev;
		struct apple_dcp *dcp;
		struct apple_dp_engine *eng;
		u32 source;

		if (!np) {
			ret = -EINVAL;
			goto err_put_engines;
		}
		eng_pdev = of_find_device_by_node(np);
		of_node_put(np);
		if (!eng_pdev) {
			ret = -EPROBE_DEFER;
			goto err_put_engines;
		}
		dcp = platform_get_drvdata(eng_pdev);
		if (!dcp || !device_is_bound(&eng_pdev->dev)) {
			put_device(&eng_pdev->dev);
			ret = -EPROBE_DEFER;
			goto err_put_engines;
		}
		if (of_property_read_u32(eng_pdev->dev.of_node, "mux-index", &source)) {
			put_device(&eng_pdev->dev);
			ret = -EINVAL;
			goto err_put_engines;
		}
		if (!device_link_add(dev, &eng_pdev->dev, DL_FLAG_AUTOREMOVE_CONSUMER)) {
			put_device(&eng_pdev->dev);
			ret = -ENOMEM;
			goto err_put_engines;
		}
		dcp_lifecycle_lock();
		eng = floating_engine_get_locked(eng_pdev, dcp, source);
		dcp_lifecycle_unlock();
		put_device(&eng_pdev->dev);
		if (IS_ERR(eng)) {
			ret = PTR_ERR(eng);
			goto err_put_engines;
		}
		port->candidates[port->num_candidates++] = eng;
	}

	shared_count = of_count_phandle_with_args(dev->of_node, "apple,shared-display-engines", NULL);
	if (shared_count > 0) {
		port->shared_engines = devm_kcalloc(dev, shared_count,
						    sizeof(*port->shared_engines), GFP_KERNEL);
		if (!port->shared_engines) {
			ret = -ENOMEM;
			goto err_put_engines;
		}
		for (i = 0; i < shared_count; i++) {
			struct device_node *np = of_parse_phandle(dev->of_node,
							  "apple,shared-display-engines", i);
			struct platform_device *spdev;

			if (!np)
				continue;
			spdev = of_find_device_by_node(np);
			of_node_put(np);
			if (!spdev) {
				ret = -EPROBE_DEFER;
				goto err_put_shared;
			}
			if (!platform_get_drvdata(spdev) || !device_is_bound(&spdev->dev)) {
				put_device(&spdev->dev);
				ret = -EPROBE_DEFER;
				goto err_put_shared;
			}
			port->shared_engines[port->num_shared_engines++] = spdev;
		}
	}

	dcp_lifecycle_lock();
	port->bound_at = jiffies;
	list_add_tail(&port->node, &floating_ports);
	dcp_lifecycle_unlock();

	desc.fwnode = dev_fwnode(dev);
	desc.set = floating_dp_set;
	desc.drvdata = port;
	port->mux = typec_mux_register(dev, &desc);
	if (IS_ERR(port->mux)) {
		ret = PTR_ERR(port->mux);
		dcp_lifecycle_lock();
		list_del(&port->node);
		dcp_lifecycle_unlock();
		goto err_put_shared;
	}

	snprintf(name, sizeof(name), "floating-dp-atc%u", port->target);
	port->debugfs = debugfs_create_dir(name, NULL);
	debugfs_create_file("state", 0400, port->debugfs, port, &floating_dp_fops);
	dev_info(dev, "Floating DP ATC%u registered (%u pool engines, max_active=%u)\n",
		 port->target, port->num_candidates, port->max_active_displays);
	mod_delayed_work(system_unbound_wq, &port->work, 0);
	return devm_add_action_or_reset(dev, floating_dp_stop, port);

err_put_shared:
	for (i = 0; i < port->num_shared_engines; i++)
		put_device(&port->shared_engines[i]->dev);
err_put_engines:
	dcp_lifecycle_lock();
	for (i = 0; i < port->num_candidates; i++)
		floating_engine_put_locked(port->candidates[i]);
	dcp_lifecycle_unlock();
	return ret;
}

static const struct of_device_id floating_dp_match[] = {
	{ .compatible = "apple,t6050-floating-dp" },
	{ .compatible = "apple,floating-dp" },
	{}
};
MODULE_DEVICE_TABLE(of, floating_dp_match);

static struct platform_driver floating_dp_driver = {
	.probe = floating_dp_probe,
	.driver = { .name = "apple-floating-dp", .of_match_table = floating_dp_match },
};

static int fixed_dp_pm_notify(struct notifier_block *nb, unsigned long action, void *data)
{
	struct apple_fixed_dp *port;
	struct apple_floating_dp *fport;
	if (action != PM_SUSPEND_PREPARE && action != PM_POST_SUSPEND)
		return NOTIFY_DONE;
	dcp_lifecycle_lock();
	display_sleeping = action == PM_SUSPEND_PREPARE;
	if (!display_sleeping) {
		list_for_each_entry(port, &fixed_ports, node)
			queue_work(system_unbound_wq, &port->work);
		list_for_each_entry(fport, &floating_ports, node)
			mod_delayed_work(system_unbound_wq, &fport->work, 0);
	}
	dcp_lifecycle_unlock();
	return NOTIFY_OK;
}
static struct notifier_block fixed_dp_pm_notifier = { .notifier_call = fixed_dp_pm_notify };
int dcp_typec_register(void)
{
	int ret = register_pm_notifier(&fixed_dp_pm_notifier);
	if (ret) return ret;
	ret = platform_driver_register(&fixed_dp_driver);
	if (ret) {
		unregister_pm_notifier(&fixed_dp_pm_notifier);
		return ret;
	}
	ret = platform_driver_register(&floating_dp_driver);
	if (ret) {
		platform_driver_unregister(&fixed_dp_driver);
		unregister_pm_notifier(&fixed_dp_pm_notifier);
		return ret;
	}
	return 0;
}
void dcp_typec_unregister(void)
{
	platform_driver_unregister(&floating_dp_driver);
	platform_driver_unregister(&fixed_dp_driver);
	unregister_pm_notifier(&fixed_dp_pm_notifier);
}
