// SPDX-License-Identifier: GPL-2.0-only OR MIT
/* Opt-in T8132 display-engine lifecycle. Keep all providers bound. */
#include <linux/debugfs.h>
#include <linux/gpio/consumer.h>
#include <drm/drm_modeset_lock.h>
#include <linux/iopoll.h>
#include <linux/module.h>
#include <linux/mfd/syscon.h>
#include <linux/regmap.h>
#include <linux/of.h>
#include <linux/of_graph.h>
#include <linux/of_platform.h>
#include <linux/pm_runtime.h>
#include <linux/seq_file.h>
#include <linux/soc/apple/pmgr.h>
#include <linux/soc/apple/dart.h>
#include <linux/soc/apple/pmp-report.h>
#include <linux/soc/apple/rtkit.h>
#include <linux/uaccess.h>

#include "afk.h"
#include "av.h"
#include "dcp.h"
#include "retirement.h"
#include "trace.h"

#define DCP_CPU_CONTROL 0x44
#define DCP_CPU_RUN BIT(4)
/*
 * No grace period: an unused engine retires as soon as idle_eligible()
 * allows. A not-yet-eligible engine (CRTC still being disabled, audio
 * card not registered yet, firmware queues still draining) is retried
 * with a doubling interval.
 */
#define DCP_IDLE_RETRY_MIN msecs_to_jiffies(1000)
#define DCP_IDLE_RETRY_MAX msecs_to_jiffies(16000)

static bool retire_unused = true;
module_param(retire_unused, bool, 0444);
MODULE_PARM_DESC(retire_unused, "Retire unused Apple display engines (default on)");

bool dcp_retirement_policy_enabled(void)
{
	static const char * const compats[] = { "apple,dcpext", "apple,dcp" };
	struct device_node *np;
	unsigned int i;

	if (!retire_unused)
		return false;
	for (i = 0; i < ARRAY_SIZE(compats); i++) {
		for_each_compatible_node(np, NULL, compats[i]) {
			if (of_device_is_available(np) &&
			    of_property_match_string(np, "power-domain-names", "cpu") >= 0) {
				of_node_put(np);
				return true;
			}
		}
	}
	return false;
}

enum dcp_idle_state { DCP_IDLE_BOOTING, DCP_IDLE_READY, DCP_IDLE_RETIRING,
	DCP_IDLE_RETIRED, DCP_IDLE_WAKING, DCP_IDLE_FAILED };
static const char * const idle_names[] = {
	"booting", "ready", "retiring", "retired", "waking", "failed",
};

struct dcp_retirement {
	struct apple_dcp *dcp;
	struct delayed_work work;
	struct dentry *debugfs;
	struct device_node *cpu_node, *fe_node, *sys_node, *report_node;
	struct regmap *shared;
	u32 shared_request_bit, shared_power_bit;
	struct device *report_owner;
	spinlock_t rpc_lock;
	unsigned int rpc_count;
	bool rpc_blocked, ever_used, stopping, pm_held, piodma_held, av_was_open;
	bool primary, logical_off, manual_disable, resume_retired, hpd_parked;
	bool retained_client, expects_port, core_stopped, recovery_failed;
	enum dcp_idle_state state;
	const char *stage;
	int error;
	u32 saved_run;
	unsigned long retry_delay;
	unsigned int retire_count, restart_count;
};

/* Callers hold the lifecycle lock. */
static void idle_kick(struct dcp_retirement *idle)
{
	if (READ_ONCE(idle->stopping))
		return;
	idle->retry_delay = DCP_IDLE_RETRY_MIN;
	mod_delayed_work(system_unbound_wq, &idle->work, 0);
}

static void idle_retry(struct dcp_retirement *idle)
{
	mod_delayed_work(system_unbound_wq, &idle->work, idle->retry_delay);
	idle->retry_delay = min(idle->retry_delay * 2, DCP_IDLE_RETRY_MAX);
}

static void idle_stage(struct dcp_retirement *idle, const char *stage)
{
	idle->stage = stage;
	trace_dcp_retirement_stage(idle->dcp, stage);
}

bool dcp_retirement_is_primary(struct apple_dcp *dcp)
{
	return dcp->retirement && dcp->retirement->primary;
}

bool dcp_retirement_transport_required(struct apple_dcp *dcp)
{
	return dcp->retirement != NULL;
}

bool dcp_retirement_defer_poweroff(struct apple_dcp *dcp)
{
	if (!dcp_retirement_is_primary(dcp) ||
	    !READ_ONCE(dcp->retirement->manual_disable))
		return false;
	WRITE_ONCE(dcp->retirement->manual_disable, false);
	WRITE_ONCE(dcp->retirement->logical_off, true);
	dcp->valid_mode = false;
	dev_info(dcp->dev, "CRTC disabled; retaining firmware until explicit retirement\n");
	return true;
}

bool dcp_retirement_logically_off(struct apple_dcp *dcp)
{
	return dcp_retirement_is_primary(dcp) &&
		READ_ONCE(dcp->retirement->logical_off);
}

bool dcp_retirement_retained_display(struct apple_dcp *dcp)
{
	return dcp->retirement && dcp->retirement->retire_count &&
		(dcp->retirement->primary || dcp->retirement->retained_client);
}

bool dcp_retirement_display_was_used(struct apple_dcp *dcp)
{
	return dcp->retirement && READ_ONCE(dcp->retirement->ever_used);
}

int dcp_retirement_rpc_get(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;
	unsigned long flags;
	int ret = 0;

	if (!idle)
		return 0;
	spin_lock_irqsave(&idle->rpc_lock, flags);
	if (idle->rpc_blocked)
		ret = -EHOSTDOWN;
	else
		idle->rpc_count++;
	spin_unlock_irqrestore(&idle->rpc_lock, flags);
	return ret;
}

void dcp_retirement_rpc_put(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;
	unsigned long flags;

	if (!idle)
		return;
	spin_lock_irqsave(&idle->rpc_lock, flags);
	WARN_ON(!idle->rpc_count);
	idle->rpc_count--;
	spin_unlock_irqrestore(&idle->rpc_lock, flags);
}

static int idle_block_rpc(struct dcp_retirement *idle)
{
	unsigned long flags;
	int ret = 0;

	spin_lock_irqsave(&idle->rpc_lock, flags);
	if (idle->rpc_count)
		ret = -EBUSY;
	else
		idle->rpc_blocked = true;
	spin_unlock_irqrestore(&idle->rpc_lock, flags);
	return ret;
}

static void idle_unblock_rpc(struct dcp_retirement *idle)
{
	unsigned long flags;

	spin_lock_irqsave(&idle->rpc_lock, flags);
	idle->rpc_blocked = false;
	spin_unlock_irqrestore(&idle->rpc_lock, flags);
}

void dcp_retirement_note_use(struct apple_dcp *dcp)
{
	if (dcp->retirement)
		WRITE_ONCE(dcp->retirement->ever_used, true);
}

bool dcp_retirement_failed(struct apple_dcp *dcp)
{
	return dcp->retirement &&
		READ_ONCE(dcp->retirement->state) == DCP_IDLE_FAILED;
}

bool dcp_retirement_is_retired(struct apple_dcp *dcp)
{
	return dcp->retirement &&
		READ_ONCE(dcp->retirement->state) == DCP_IDLE_RETIRED;
}

static int idle_failure(struct dcp_retirement *idle, int ret)
{
	idle->error = ret;
	idle->state = DCP_IDLE_FAILED;
	/* Keep outstanding callers' buffers alive; reject all new requests. */
	spin_lock_irq(&idle->rpc_lock);
	idle->rpc_blocked = true;
	spin_unlock_irq(&idle->rpc_lock);
	dev_err(idle->dcp->dev, "retirement failed at %s: %d (no retry)\n",
		idle->stage, ret);
	return ret;
}

/*
 * The CRTC exists from component bind, but its atomic state only from the first
 * mode-config reset of the whole display device. Until then the output is not
 * known to be off, so it does not count as idle.
 */
static bool idle_crtc_inactive(struct apple_dcp *dcp)
{
	struct drm_crtc_state *state = dcp->crtc ? READ_ONCE(dcp->crtc->base.state) : NULL;

	return state && !state->active;
}

static bool dcp_hdmi_hpd(struct apple_dcp *dcp)
{
	return dcp->hdmi_hpd && gpiod_get_value_cansleep(dcp->hdmi_hpd);
}

static bool dcp_typec_hpd(struct apple_dcp *dcp)
{
	unsigned long flags;
	bool hpd;

	if (!dcp->typec_hpd_mux)
		return false;
	spin_lock_irqsave(&dcp->typec_hpd_lock, flags);
	hpd = dcp->typec_hpd_level;
	spin_unlock_irqrestore(&dcp->typec_hpd_lock, flags);
	return hpd;
}

static bool dcp_has_fixed_output(struct apple_dcp *dcp)
{
	return dcp->fixed_dp || dcp_is_floating_dp(dcp) ||
	       dcp->hdmi_hpd || dcp->typec_hpd_mux;
}

static bool dcp_fixed_output_hpd(struct apple_dcp *dcp)
{
	return dcp_fixed_dp_hpd(dcp) || dcp_floating_dp_hpd(dcp) ||
	       dcp_hdmi_hpd(dcp) || dcp_typec_hpd(dcp);
}

static bool idle_eligible(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;

	/* A Type-C engine is unused only once its port(s) say no sink is there. */
	if (idle && idle->expects_port) {
		if (dcp_is_floating_dp(dcp)) {
			if (!dcp_floating_dp_settled(dcp))
				return false;
		} else if (!dcp_fixed_dp_settled(dcp)) {
			return false;
		}
	}
	return idle && !idle->stopping &&
		(idle->primary ? (READ_ONCE(idle->logical_off) &&
		 idle_crtc_inactive(dcp)) :
		 (dcp_has_fixed_output(dcp) ? (!dcp_fixed_output_hpd(dcp) &&
		 !dcp->dptxport[0].connected &&
		 idle_crtc_inactive(dcp)) :
		 (!READ_ONCE(idle->ever_used) && !dcp->phy))) &&
		!dcp->crashed && dcp->active &&
		!dcp->valid_mode && !dcp->during_modeset &&
		(idle->primary ||
		 (dcp->connector && !READ_ONCE(dcp->connector->connected))) &&
		iomfb_channels_idle(dcp);
}

static unsigned int idle_endpoints(struct apple_dcp *dcp,
				  struct apple_dcp_afkep **eps)
{
	struct apple_dcp_afkep *all[] = {
		dcp->systemep, dcp->ibootep, dcp->dptxep, dcp->avep,
		dcp->avauxep, dcp->dpavctrlep, dcp->dpdevep, dcp->dpsacep,
		dcp->remoteallocep, dcp->epicep2c, dcp->expertep,
		dcp->epicep25, dcp->hdcpep, dcp->dcpavservep,
	};
	unsigned int i, j, n = 0;

	for (i = 0; i < ARRAY_SIZE(all); i++)
		if (!IS_ERR_OR_NULL(all[i]))
			eps[n++] = all[i];
	for (i = 0; i < ARRAY_SIZE(dcp->diag_aux_eps); i++) {
		struct apple_dcp_afkep *aux = dcp->diag_aux_eps[i];
		bool seen = false;

		if (IS_ERR_OR_NULL(aux))
			continue;
		for (j = 0; j < n; j++) {
			if (eps[j] == aux) {
				seen = true;
				break;
			}
		}
		if (!seen)
			eps[n++] = aux;
	}
	return n;
}

static int idle_drain_services(struct apple_dcp *dcp)
{
	struct apple_dcp_afkep *eps[32];
	unsigned int i, j, n = idle_endpoints(dcp, eps);
	unsigned long flags;
	bool busy;

	for (i = 0; i < n; i++) {
		flush_workqueue(eps[i]->wq);
		spin_lock_irqsave(&eps[i]->lock, flags);
		busy = !list_empty(&eps[i]->compact_cmds);
		spin_unlock_irqrestore(&eps[i]->lock, flags);
		if (busy)
			return -EBUSY;
		for (j = 0; j < eps[i]->num_channels; j++) {
			struct apple_epic_service *srv = &eps[i]->services[j];

			spin_lock_irqsave(&srv->lock, flags);
			busy = !bitmap_empty(srv->cmd_map, MAX_PENDING_CMDS);
			spin_unlock_irqrestore(&srv->lock, flags);
			if (busy)
				return -EBUSY;
		}
	}
	return 0;
}

static int idle_prepare_endpoints(struct apple_dcp *dcp)
{
	struct apple_dcp_afkep *eps[32], *tmp;
	unsigned int i, j, n = idle_endpoints(dcp, eps);
	int ret;

	/* Native retirement walks every started transport in descending order. */
	for (i = 0; i < n; i++)
		for (j = i + 1; j < n; j++)
			if (eps[i]->endpoint < eps[j]->endpoint) {
				tmp = eps[i]; eps[i] = eps[j]; eps[j] = tmp;
			}
	for (i = 0; i < n; i++) {
		ret = afk_retained_idle(eps[i]);
		if (ret)
			return ret;
	}
	return 0;
}

static int idle_resume_endpoints(struct apple_dcp *dcp)
{
	struct apple_dcp_afkep *eps[32], *tmp;
	unsigned int i, j, n = idle_endpoints(dcp, eps);
	int ret;

	/* The retained reconnect walks the existing transports upwards. It
	 * does not allocate new rings or restart the RTKit endpoints.
	 */
	for (i = 0; i < n; i++)
		for (j = i + 1; j < n; j++)
			if (eps[i]->endpoint > eps[j]->endpoint) {
				tmp = eps[i]; eps[i] = eps[j]; eps[j] = tmp;
			}
	for (i = 0; i < n; i++) {
		ret = afk_retained_resume(eps[i]);
		if (ret)
			return ret;
		flush_workqueue(eps[i]->wq);
	}
	return 0;
}

/* Shared display requests are serialized by the lifecycle mutex.
 * Preserve other engines' votes; the notification is the request population.
 */
static int idle_shared_lifecycle(struct dcp_retirement *idle, bool on)
{
	const u32 offsets[] = { 0xc028, 0x4000, 0x9c14, 0xc020 };
	unsigned int enable, request, power, value[4];
	int i, ret;

	if (!idle->shared)
		return 0;

	if (on) {
		ret = regmap_update_bits(idle->shared, 0xc024, 3, 3);
		if (ret)
			return ret;
	}
	ret = regmap_read(idle->shared, 0xc028, &enable);
	if (!ret)
		ret = regmap_read(idle->shared, 0x4000, &request);
	if (!ret)
		ret = regmap_read(idle->shared, 0xc020, &power);
	if (ret)
		return ret;
	value[0] = on ? enable | BIT(idle->shared_request_bit) :
		enable & ~BIT(idle->shared_request_bit);
	value[1] = on ? request | BIT(idle->shared_request_bit) :
		request & ~BIT(idle->shared_request_bit);
	value[2] = hweight32(value[1] & 7);
	value[3] = on ? power | BIT(idle->shared_power_bit) :
		power & ~BIT(idle->shared_power_bit);
	for (i = 0; i < ARRAY_SIZE(offsets); i++) {
		ret = regmap_write(idle->shared, offsets[i], value[i]);
		if (ret)
			return ret;
	}
	return 0;
}

static int idle_cpu_off(struct dcp_retirement *idle)
{
	struct apple_dcp *dcp = idle->dcp;
	int ret;

	if (idle->report_owner) {
		idle_stage(idle, "PMP-vote-off");
		ret = pm_runtime_put_sync_suspend(idle->report_owner);
		if (ret < 0)
			return ret;
	}
	/*
	 * The external engines share the display enable, request and power
	 * words. Clearing an idle external engine's bits there while another
	 * external engine scans out crashes the active engine's firmware
	 * (piodma_irq_command_tag_completed_mismatch); setting them, and
	 * powering the idle engine off with its bits left set, does not, and
	 * leaving them set costs no measurable power. So an external engine
	 * keeps its bits; a restart sets them again anyway.
	 */
	if (idle->primary) {
		idle_stage(idle, "shared-request-off");
		ret = idle_shared_lifecycle(idle, false);
		if (ret)
			return ret;
	}
	idle_stage(idle, "CPU-off");
	/* The domain provider owns automatic control and the gate sequencer. */
	ret = pm_runtime_put_sync_suspend(dcp->cpu_pm_dev);
	if (ret < 0)
		return ret;
	dcp->cpu_pm_held = false;
	return 0;
}

/*
 * After the power-off request RPCs and queued commands only drain; wait a
 * bounded time for that instead of giving up on the first busy check.
 */
static int idle_quiesce_rpc(struct dcp_retirement *idle)
{
	unsigned long deadline = jiffies + msecs_to_jiffies(2000);
	int ret;

	for (;;) {
		ret = idle_block_rpc(idle);
		if (!ret) {
			ret = idle_drain_services(idle->dcp);
			if (!ret)
				return 0;
			idle_unblock_rpc(idle);
		}
		if (ret != -EBUSY || time_after(jiffies, deadline))
			return ret;
		msleep(10);
	}
}

static int idle_retire_locked(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;
	u32 ctrl;
	int ret;

	if (!idle)
		return -EOPNOTSUPP;
	if (idle->state == DCP_IDLE_RETIRED)
		return 0;
	if (idle->state != DCP_IDLE_READY || !idle_eligible(dcp))
		return -EBUSY;
	if (!idle->report_owner && idle->report_node) {
#if IS_REACHABLE(CONFIG_APPLE_PMP_REPORT)
		idle->report_owner = devm_apple_pmp_report_idle_owner(dcp->dev,
								 idle->report_node);
		if (IS_ERR(idle->report_owner)) {
			ret = PTR_ERR(idle->report_owner);
			idle->report_owner = NULL;
			return ret;
		}
#else
		if (of_property_read_bool(idle->report_node, "apple,always-on"))
			return -EOPNOTSUPP;
#endif
	}
	idle->error = 0;
	dev_info(dcp->dev, "retirement: powering down engine\n");
	idle_stage(idle, "quiesce-services");
	ret = dcp_av_retire(dcp, &idle->av_was_open);
	if (ret)
		goto abort_quiesce;
	/* Last chance to abandon with nothing changed in the firmware. */
	if (!idle_eligible(dcp)) {
		ret = -EBUSY;
		dev_info(dcp->dev,
			 "retirement: display came back before the power-down, abandoned\n");
		goto abort_quiesce;
	}
	/*
	 * Point of no return. Once the firmware has been told to turn the
	 * display and engine off, an abort cannot put it back: a later connect
	 * on that engine never completes. So the sequence always runs to the
	 * end from here. A display plugged in meanwhile is picked up by the
	 * pending HPD work, which restarts the engine (the ordinary plug into
	 * a retired engine).
	 */
	idle_stage(idle, idle->primary ? "display-state-off/A500" : "engine-power/A500");
	ret = iomfb_retained_display_off(dcp,
		(idle->primary || dcp_has_fixed_output(dcp)) && idle->ever_used);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "block-RPC");
	ret = idle_quiesce_rpc(idle);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "check-unclaimed");
	if (!idle_eligible(dcp))
		dev_info(dcp->dev,
			 "retirement: display came back during power-down, restarting afterwards\n");
	idle_stage(idle, "AFK-control2");
	ret = idle_prepare_endpoints(dcp);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "shared-request-on");
	ret = idle_shared_lifecycle(idle, true);
	if (ret)
		return idle_failure(idle, ret);
	idle->state = DCP_IDLE_RETIRING;
	idle_stage(idle, "AP-201");
	ret = apple_rtkit_idle_ap(dcp->rtk);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "IOP-201");
	ret = apple_rtkit_idle_iop(dcp->rtk);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "park-mailbox");
	ret = apple_rtkit_park(dcp->rtk);
	if (ret)
		return idle_failure(idle, ret);
	ret = idle_drain_services(dcp);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "clear-RUN");
	ctrl = readl(dcp->coproc_reg + DCP_CPU_CONTROL);
	idle->saved_run = ctrl;
	writel(ctrl & ~DCP_CPU_RUN, dcp->coproc_reg + DCP_CPU_CONTROL);
	/* Complete the stopped-core store before withdrawing its DMA paths. */
	if (readl(dcp->coproc_reg + DCP_CPU_CONTROL) & DCP_CPU_RUN)
		return idle_failure(idle, -EIO);
	idle->core_stopped = true;
	idle_stage(idle, "DART-streams-off");
	ret = apple_dart_retained_streams(dcp->dev, false);
	if (!ret)
		ret = apple_dart_retained_streams(&dcp->piodma->dev, false);
	if (ret)
		return idle_failure(idle, ret);
	ret = idle_cpu_off(idle);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "PIODMA-DART-idle");
	idle->piodma_held = false;
	ret = pm_runtime_put_sync_suspend(&dcp->piodma->dev);
	if (ret < 0)
		return idle_failure(idle, ret);
	idle_stage(idle, "FE/SYS-off");
	idle->pm_held = false;
	ret = pm_runtime_put_sync_suspend(dcp->dev);
	if (ret < 0)
		return idle_failure(idle, ret);
	/*
	 * The core is stopped and our votes are released, so the engine is
	 * retired whether or not genpd has switched its CPU domain off yet
	 * (during system sleep that happens at noirq).
	 */
	idle->retained_client = dcp_has_fixed_output(dcp) && idle->ever_used;
	idle->state = DCP_IDLE_RETIRED;
	idle_stage(idle, "off");
	idle->retire_count++;
	dev_info(dcp->dev, "retirement: powered off engine (%u)\n", idle->retire_count);
	dcp_typec_engine_retired_locked(dcp);
	return 0;
abort_quiesce:
	idle->error = ret;
	dev_info(dcp->dev, "retirement deferred at %s: %d\n", idle->stage, ret);
	idle_unblock_rpc(idle);
	if (dcp_av_restart(dcp, idle->av_was_open))
		return idle_failure(idle, -EIO);
	return ret;
}

/*
 * An unused, disconnected primary output counts as logically off for its
 * retirement. If the engine does not end up retired, undo that: while
 * logical_off is set, the engine ignores the firmware's hot-plug calls.
 */
static int idle_retire_primary_locked(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;
	bool was_off = READ_ONCE(idle->logical_off);
	int ret;

	if (idle->primary && idle_crtc_inactive(dcp) && dcp->connector &&
	    !READ_ONCE(dcp->connector->connected))
		WRITE_ONCE(idle->logical_off, true);
	ret = idle_retire_locked(dcp);
	if (ret)
		WRITE_ONCE(idle->logical_off, was_off);
	return ret;
}

/*
 * Power down an engine whose retirement failed part-way, without the
 * firmware handshakes that did not answer, so that the ordinary restart can
 * bring it back. Only what this engine still holds is released.
 */
static int idle_force_power_down(struct dcp_retirement *idle)
{
	struct apple_dcp *dcp = idle->dcp;
	u32 ctrl;
	int ret;

	/* idle_failure() already blocked new RPCs. */
	idle->state = DCP_IDLE_RETIRING;
	if (!idle->core_stopped) {
		idle_stage(idle, "recover-park");
		apple_rtkit_park(dcp->rtk);
		ctrl = readl(dcp->coproc_reg + DCP_CPU_CONTROL);
		idle->saved_run = ctrl;
		writel(ctrl & ~DCP_CPU_RUN, dcp->coproc_reg + DCP_CPU_CONTROL);
		if (readl(dcp->coproc_reg + DCP_CPU_CONTROL) & DCP_CPU_RUN)
			return -EIO;
		idle->core_stopped = true;
	}
	idle_stage(idle, "recover-DART-streams-off");
	if (idle->pm_held) {
		ret = apple_dart_retained_streams(dcp->dev, false);
		if (ret)
			return ret;
	}
	if (idle->piodma_held) {
		ret = apple_dart_retained_streams(&dcp->piodma->dev, false);
		if (ret)
			return ret;
	}
	if (dcp->cpu_pm_held) {
		ret = idle_cpu_off(idle);
		if (ret)
			return ret;
	}
	if (idle->piodma_held) {
		idle->piodma_held = false;
		ret = pm_runtime_put_sync_suspend(&dcp->piodma->dev);
		if (ret < 0)
			return ret;
	}
	if (idle->pm_held) {
		idle->pm_held = false;
		ret = pm_runtime_put_sync_suspend(dcp->dev);
		if (ret < 0)
			return ret;
	}
	idle->error = 0;
	idle->state = DCP_IDLE_RETIRED;
	idle_stage(idle, "off");
	return 0;
}

static int idle_restart_locked(struct apple_dcp *dcp, bool system_resume)
{
	struct dcp_retirement *idle = dcp->retirement;
	int ret;

	if (!idle || idle->state == DCP_IDLE_READY)
		return 0;
	if (!system_resume && dcp_lifecycle_sleeping())
		return -EBUSY;
	if (idle->state == DCP_IDLE_FAILED && !dcp->crashed &&
	    !idle->recovery_failed) {
		dev_info(dcp->dev, "retirement: recovering engine that failed at %s (%d)\n",
			 idle->stage, idle->error);
		ret = idle_force_power_down(idle);
		if (ret) {
			idle->recovery_failed = true;
			return idle_failure(idle, ret);
		}
	}
	if (idle->state != DCP_IDLE_RETIRED)
		return -EHOSTDOWN;
	idle->state = DCP_IDLE_WAKING;
	idle_stage(idle, "SYS/FE-on");
	ret = pm_runtime_resume_and_get(dcp->dev);
	if (ret < 0)
		return idle_failure(idle, ret);
	idle->pm_held = true;
	idle_stage(idle, "CPU-on");
	ret = pm_runtime_resume_and_get(dcp->cpu_pm_dev);
	if (ret < 0)
		return idle_failure(idle, ret);
	dcp->cpu_pm_held = true;
	if (idle->report_owner) {
		idle_stage(idle, "PMP-vote-on");
		ret = pm_runtime_resume_and_get(idle->report_owner);
		if (ret < 0)
			return idle_failure(idle, ret);
	}
	ret = idle_shared_lifecycle(idle, true);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "PIODMA-DART-restore");
	ret = pm_runtime_resume_and_get(&dcp->piodma->dev);
	if (ret < 0)
		return idle_failure(idle, ret);
	idle->piodma_held = true;
	ret = apple_dart_retained_streams(dcp->dev, true);
	if (!ret)
		ret = apple_dart_retained_streams(&dcp->piodma->dev, true);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "rearm-management/inbox");
	ret = apple_rtkit_rearm_retained(dcp->rtk);
	if (ret)
		return idle_failure(idle, ret);
	idle_stage(idle, "RUN");
	idle->core_stopped = false;
	writel(idle->saved_run | DCP_CPU_RUN, dcp->coproc_reg + DCP_CPU_CONTROL);
	if (!(readl(dcp->coproc_reg + DCP_CPU_CONTROL) & DCP_CPU_RUN))
		return idle_failure(idle, -EIO);
	idle_stage(idle, "firmware-Hello/epmap/ON");
	ret = apple_rtkit_boot_retained(dcp->rtk);
	if (ret)
		return idle_failure(idle, ret);
	/* Core startup is fresh, but firmware memory and application rings survive. */
	idle_stage(idle, "retained-transports-resume");
	ret = idle_resume_endpoints(dcp);
	if (ret)
		return idle_failure(idle, ret);
	idle_unblock_rpc(idle);
	idle_stage(idle, "retained-DPTX-service");
	if (!dcp->active)
		return idle_failure(idle, -ENODEV);
	if (!dcp_has_panel(dcp)) {
		if (!dcp->dptxport[0].service)
			return idle_failure(idle, -ENODEV);
		ret = dptxport_validate_connection(dcp->dptxport[0].service, 0,
						 dcp->dptx_phy, dcp->dptx_die);
		if (ret)
			return idle_failure(idle, ret);
	}
	ret = dcp_av_restart(dcp, idle->av_was_open);
	if (ret)
		return idle_failure(idle, ret);
	idle->state = DCP_IDLE_READY;
	idle_stage(idle, "ready");
	idle->restart_count++;
	if (!idle->primary)
		idle_kick(idle);
	if (idle->primary)
		idle->logical_off = false;
	if (idle->primary || dcp_has_fixed_output(dcp))
		dcp->hotplug_keepalive = false;
	if (idle->hpd_parked) {
		enable_irq(dcp->hdmi_hpd_irq);
		idle->hpd_parked = false;
	}
	dev_info(dcp->dev, "retirement: ready, retained services answered (%u)\n",
		 idle->restart_count);
	return 0;
}

int dcp_retirement_restart_locked(struct apple_dcp *dcp)
{
	return idle_restart_locked(dcp, false);
}

/*
 * Retry only while the engine can still become eligible on its own. A fixed
 * port with its sink present waits for the unplug kick instead; a used
 * engine without a fixed port is never eligible.
 */
static bool idle_should_retry(struct apple_dcp *dcp, int ret)
{
	struct dcp_retirement *idle = dcp->retirement;

	if ((ret != -EBUSY && ret != -EPROBE_DEFER) || idle->stopping ||
	    idle->state != DCP_IDLE_READY)
		return false;
	if (dcp_has_fixed_output(dcp))
		return !dcp_fixed_output_hpd(dcp);
	return !READ_ONCE(idle->ever_used);
}

static void idle_work(struct work_struct *work)
{
	struct dcp_retirement *idle = container_of(to_delayed_work(work),
						 struct dcp_retirement, work);
	int ret;

	dcp_lifecycle_lock();
	if (dcp_lifecycle_sleeping()) {
		/* The suspend callback retires during a transition; check later. */
		if (!idle->stopping && idle->state == DCP_IDLE_READY)
			mod_delayed_work(system_unbound_wq, &idle->work, DCP_IDLE_RETRY_MIN);
	} else {
		ret = idle_retire_locked(idle->dcp);
		if (idle_should_retry(idle->dcp, ret))
			idle_retry(idle);
	}
	dcp_lifecycle_unlock();
}

void dcp_retirement_ready_locked(struct apple_dcp *dcp)
{
	if (!dcp->retirement || dcp->retirement->state != DCP_IDLE_BOOTING)
		return;
	dcp->retirement->state = DCP_IDLE_READY;
	dcp->retirement->stage = "ready";
	if (!dcp->retirement->primary)
		idle_kick(dcp->retirement);
}

/*
 * The CRTC of a disconnected fixed-port engine has just been turned off:
 * that was the last thing keeping it from being eligible, so try now
 * rather than at the next retry. The work takes the lifecycle lock.
 */
void dcp_retirement_crtc_off(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;

	if (idle && !idle->primary && dcp_has_fixed_output(dcp) && !READ_ONCE(idle->stopping))
		mod_delayed_work(system_unbound_wq, &idle->work, 0);
}

void dcp_retirement_unplug_locked(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;

	/*
	 * Fixed outputs become eligible after HPD and the CRTC are both off;
	 * the power-down starts at once (no grace period). A replug before
	 * its point of no return abandons it with nothing changed; after it,
	 * the power-down finishes and the HPD work restarts the engine.
	 */
	if (!idle || idle->primary || idle->stopping)
		return;
	dev_dbg(dcp->dev, "retirement: unplug, power-down requested\n");
	idle_kick(idle);
}

/*
 * Retire an unused ready engine from system suspend, as an idle engine
 * would be at runtime. An engine with a display in use takes the existing
 * suspend path. An engine that is not eligible right now (for example its
 * firmware queues are still busy) also takes that path instead of failing
 * the transition. Retired external engines are not restarted on resume:
 * hot-plug restarts them when a display needs them. The primary engine is
 * restarted on resume.
 */
int dcp_retirement_suspend(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;
	int ret;

	if (!idle || (READ_ONCE(idle->ever_used) && !dcp_has_fixed_output(dcp)) ||
	    dcp_fixed_output_hpd(dcp))
		return 0;
	dcp_lifecycle_lock();
	if (idle->state == DCP_IDLE_RETIRED ||
	    (idle->state == DCP_IDLE_FAILED && idle->core_stopped)) {
		ret = 1;
	} else if (idle->state == DCP_IDLE_FAILED) {
		/*
		 * Failed before its core was stopped: the core may still run
		 * and DMA, so keep its domains on through the normal path.
		 */
		ret = 0;
	} else {
		ret = idle_retire_primary_locked(dcp);
		if (ret == -EBUSY || ret == -EPROBE_DEFER)
			ret = 0;
		else if (!ret)
			ret = 1;
	}
	if (ret == 1)
		idle->resume_retired = true;
	dcp_lifecycle_unlock();
	return ret;
}

int dcp_retirement_resume(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;
	int ret = 0;

	if (!idle || !idle->resume_retired)
		return 0;
	dcp_lifecycle_lock();
	/*
	 * Only fixed DP ports restart their engine on hot-plug. The primary
	 * engine (the mini's HDMI) has no such path, so bring it back here as
	 * before; otherwise a display connected after the sleep never shows.
	 */
	if (idle->primary)
		ret = idle_restart_locked(dcp, true);
	if (!ret)
		idle->resume_retired = false;
	dcp_lifecycle_unlock();
	return ret ? ret : 1;
}

int dcp_retirement_runtime_suspend(struct device *dev)
{
	struct apple_dcp *dcp = dev_get_drvdata(dev);

	int ret;

	/* Allow T8140 retained-idle path (neo_diag_idle_one) to runtime-suspend. */
	if (!dcp->retirement && dcp->diag_idle_done)
		return 0;

	/* A retiring or retired engine has no use for its FE domain. */
	if (!dcp->retirement || (dcp->retirement->state != DCP_IDLE_RETIRING &&
	    dcp->retirement->state != DCP_IDLE_RETIRED))
		return -EBUSY;
	if (!dcp->fe_pm_dev || !dcp->fe_pm_held)
		return 0;
	ret = pm_runtime_put_sync_suspend(dcp->fe_pm_dev);
	if (ret < 0)
		return ret;
	dcp->fe_pm_held = false;
	return 0;
}

int dcp_retirement_runtime_resume(struct device *dev)
{
	struct apple_dcp *dcp = dev_get_drvdata(dev);
	int ret;

	if (!dcp->fe_pm_dev || dcp->fe_pm_held)
		return 0;
	ret = pm_runtime_resume_and_get(dcp->fe_pm_dev);
	if (ret < 0)
		return ret;
	dcp->fe_pm_held = true;
	return 0;
}

int dcp_retirement_mapping_context(struct device *dev)
{
	int ret;

	if (!dcp_retirement_policy_enabled() || pm_runtime_enabled(dev))
		return 0;
	/*
	 * The DRM allocation context does not issue DMA. DART map/unmap
	 * operations take their own temporary RPM references; the real DCP owns
	 * the persistent hardware vote, including its PIODMA child. Enable
	 * runtime PM in the suspended state before driver bind completes so
	 * apple-dart's BUS_NOTIFY_BOUND_DRIVER notifier does not pin every
	 * attached DART (including retired external display engines) active.
	 */
	ret = pm_runtime_set_suspended(dev);
	if (ret)
		return ret;
	return devm_pm_runtime_enable(dev);
}

static int idle_show(struct seq_file *m, void *data)
{
	struct apple_dcp *dcp = m->private;
	struct dcp_retirement *idle = dcp->retirement;
	u32 cpu = 0, fe = 0, sys = 0, ap, iop;

	dcp_lifecycle_lock();
	apple_rtkit_power_state(dcp->rtk, &ap, &iop);
	seq_printf(m, "RTKit_AP=%#x IOP=%#x\n", ap, iop);
	apple_pmgr_read_state(idle->cpu_node, &cpu);
	apple_pmgr_read_state(idle->fe_node, &fe);
	apple_pmgr_read_state(idle->sys_node, &sys);
	seq_printf(m, "state=%s stage=%s error=%d used=%u rpc=%u blocked=%u retire=%u restart=%u\n",
		idle_names[idle->state], idle->stage, idle->error, idle->ever_used,
		idle->rpc_count, idle->rpc_blocked, idle->retire_count, idle->restart_count);
	seq_printf(m, "CPU=%#x FE=%#x SYS=%#x saved_RUN=%#x\n", cpu, fe, sys, idle->saved_run);
	seq_printf(m, "runtime_suspended=%u usage=%d RTKit_running=%u RTKit_crashed=%u\n",
		pm_runtime_suspended(dcp->dev), atomic_read(&dcp->dev->power.usage_count),
		apple_rtkit_is_running(dcp->rtk), apple_rtkit_is_crashed(dcp->rtk));
	{
		struct device_node *ep, *audio, *pd;
		u32 value;

		ep = of_graph_get_endpoint_by_regs(dcp->dev->of_node, 0, 0);
		audio = of_graph_get_remote_port_parent(ep);
		of_node_put(ep);
		pd = of_parse_phandle(audio, "power-domains", 0);
		if (pd && !apple_pmgr_read_state(pd, &value))
			seq_printf(m, "DPA=%#x\n", value);
		of_node_put(pd);
		of_node_put(audio);
	}
#if IS_REACHABLE(CONFIG_APPLE_PMP_REPORT)
	{
		struct device_node *node = idle->report_node ?
			of_get_parent(idle->report_node) :
			of_find_compatible_node(NULL, NULL, "apple,t8132-pmp-v2-report");
		struct platform_device *provider;
		u64 target, actual, status;

		provider = node ? of_find_device_by_node(node) : NULL;
		of_node_put(node);
		if (provider) {
			if (!apple_pmp_report_snapshot(&provider->dev, &target, &actual, &status))
				seq_printf(m, "PMP_target=%#llx actual=%#llx status=%#llx\n",
					 target, actual, status);
			put_device(&provider->dev);
		}
	}
#endif
	/* A failed transition can leave FE on after the CPU is already off.
	 * FE alone does not make the ASC registers accessible. Only inspect
	 * the island while the ready engine owns its normal power votes.
	 */
	if (idle->state == DCP_IDLE_READY &&
	    (cpu & 0xf0) == 0xf0 && (fe & 0xf0) == 0xf0) {
		u32 fw, scanout;

		seq_printf(m, "CPU_CONTROL=%#x\n", readl(dcp->coproc_reg + DCP_CPU_CONTROL));
		if (!apple_dart_retained_state(dcp->dev, &fw) &&
		    !apple_dart_retained_state(&dcp->piodma->dev, &scanout))
			seq_printf(m, "DART_enabled_fw=%#x scanout=%#x\n", fw, scanout);
	}
	dcp_lifecycle_unlock();
	return 0;
}
DEFINE_SHOW_ATTRIBUTE(idle);

static ssize_t idle_control_write(struct file *file, const char __user *buf,
				  size_t len, loff_t *pos)
{
	struct apple_dcp *dcp = file->private_data;
	char command[16];
	int ret;

	if (!len || len >= sizeof(command))
		return -EINVAL;
	if (copy_from_user(command, buf, len))
		return -EFAULT;
	command[len] = 0;
	if (dcp_retirement_is_primary(dcp))
		drm_modeset_lock_all(dcp->crtc->base.dev);
	dcp_lifecycle_lock();
	if (sysfs_streq(command, "prepare")) {
		/* Explicit primary-output test only: arm the next DRM disable.
		 * Ordinary DPMS and hot-unplug retain the existing keepalive path.
		 */
		if (!dcp_retirement_is_primary(dcp) ||
		    dcp->retirement->state != DCP_IDLE_READY)
			ret = -EINVAL;
		else {
			WRITE_ONCE(dcp->retirement->manual_disable, true);
			ret = 0;
		}
	} else if (sysfs_streq(command, "retire")) {
		/* An unused disconnected main output is already logically off.
		 * Do not require a modeset solely to exercise its firmware cycle.
		 */
		if (dcp_retirement_is_primary(dcp) &&
		    !dcp_retirement_display_was_used(dcp))
			ret = idle_retire_primary_locked(dcp);
		else
			ret = idle_retire_locked(dcp);
	} else if (sysfs_streq(command, "restart"))
		ret = dcp_retirement_restart_locked(dcp);
	else
		ret = -EINVAL;
	dcp_lifecycle_unlock();
	if (dcp_retirement_is_primary(dcp))
		drm_modeset_unlock_all(dcp->crtc->base.dev);
	return ret ? ret : len;
}
static const struct file_operations idle_control_fops = {
	.owner = THIS_MODULE, .open = simple_open, .write = idle_control_write,
	.llseek = noop_llseek,
};

int dcp_retirement_init(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle;
	int ret;

	if (!dcp_retirement_policy_enabled() || !dcp->cpu_pm_dev ||
	    dcp->fw_compat != DCP_FIRMWARE_V_26_6 ||
	    (!of_device_is_compatible(dcp->dev->of_node, "apple,dcpext") &&
	     !of_device_is_compatible(dcp->dev->of_node, "apple,dcp")))
		return 0;
	idle = devm_kzalloc(dcp->dev, sizeof(*idle), GFP_KERNEL);
	if (!idle)
		return -ENOMEM;
	idle->dcp = dcp;
	idle->primary = !of_device_is_compatible(dcp->dev->of_node, "apple,dcpext");
	/*
	 * An engine wired to a fixed Type-C port is not unused until that port
	 * has bound and reported whether a sink is present: the port can bind
	 * seconds after the engine is ready.
	 */
	idle->expects_port = !idle->primary &&
		of_property_present(dcp->dev->of_node, "apple,dp-altmode");
	idle_stage(idle, "booting");
	spin_lock_init(&idle->rpc_lock);
	INIT_DELAYED_WORK(&idle->work, idle_work);
	idle->cpu_node = of_parse_phandle(dcp->dev->of_node, "power-domains", 1);
	idle->fe_node = of_parse_phandle(dcp->dev->of_node, "power-domains", 0);
	idle->sys_node = of_parse_phandle(idle->fe_node, "power-domains", 0);
	idle->report_node = of_parse_phandle(dcp->dev->of_node, "apple,retirement-report", 0);
	if (!idle->cpu_node || !idle->fe_node || !idle->sys_node) {
		ret = -EINVAL;
		goto put_nodes;
	}
	{
		struct device_node *parent = of_parse_phandle(idle->cpu_node, "power-domains", 0);

		ret = parent == idle->fe_node ? 0 : -EINVAL;
		of_node_put(parent);
		if (ret)
			goto put_nodes;
	}
	if (of_property_present(dcp->dev->of_node, "apple,retirement-shared-control")) {
		u32 bits[2];

		ret = of_property_read_u32_array(dcp->dev->of_node,
						"apple,retirement-shared-bits", bits, 2);
		if (ret || bits[0] > 2 || bits[1] > 31) {
			ret = -EINVAL;
			goto put_nodes;
		}
		idle->shared_request_bit = bits[0];
		idle->shared_power_bit = bits[1];
		idle->shared = syscon_regmap_lookup_by_phandle(dcp->dev->of_node,
						"apple,retirement-shared-control");
		if (IS_ERR(idle->shared)) {
			ret = PTR_ERR(idle->shared);
			goto put_nodes;
		}
	}
	/*
	 * Use enable() + resume_and_get() rather than set_active() because
	 * IOMMU/mailbox RPM suppliers may have already runtime-suspended while
	 * DCP deferred probe. dcp_retirement_runtime_resume() is a no-op while
	 * dcp->fe_pm_held is already true.
	 */
	pm_runtime_enable(dcp->dev);
	ret = pm_runtime_resume_and_get(dcp->dev);
	if (ret < 0) {
		pm_runtime_disable(dcp->dev);
		goto put_nodes;
	}
	idle->pm_held = true;
	/* Keep both firmware and PIODMA/scanout DART contexts live while the
	 * coprocessor can DMA. Restore them before CPU/RUN on a later wake.
	 * Use resume_and_get() because the PIODMA IOMMU supplier may have
	 * already runtime-suspended while DCP deferred probe.
	 */
	pm_runtime_enable(&dcp->piodma->dev);
	ret = pm_runtime_resume_and_get(&dcp->piodma->dev);
	if (ret < 0) {
		pm_runtime_disable(&dcp->piodma->dev);
		pm_runtime_disable(dcp->dev);
		pm_runtime_put_noidle(dcp->dev);
		goto put_nodes;
	}
	idle->piodma_held = true;
	dcp->retirement = idle;
	idle->debugfs = debugfs_create_dir(dev_name(dcp->dev), NULL);
	debugfs_create_file("retirement_state", 0400, idle->debugfs, dcp, &idle_fops);
	debugfs_create_file("retirement", 0200, idle->debugfs, dcp, &idle_control_fops);
	return 0;
put_nodes:
	of_node_put(idle->report_node);
	of_node_put(idle->sys_node);
	of_node_put(idle->fe_node);
	of_node_put(idle->cpu_node);
	return ret;
}

/*
 * Bring a cleanly retired engine back online before DRM unregister, atomic
 * shutdown, and component unbind so DART TLB maintenance and endpoint/IOMFB
 * teardown run against powered hardware. Never attempt recovery on an engine
 * whose retirement previously failed.
 */
int dcp_retirement_prepare_unbind(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;
	int ret = 0;

	if (!idle)
		return 0;

	WRITE_ONCE(idle->stopping, true);
	cancel_delayed_work_sync(&idle->work);
	dcp_lifecycle_lock();
	if (idle->state == DCP_IDLE_RETIRED)
		ret = idle_restart_locked(dcp, false);
	dcp_lifecycle_unlock();
	return ret;
}

void dcp_retirement_stop(struct apple_dcp *dcp)
{
	struct dcp_retirement *idle = dcp->retirement;

	if (!idle)
		return;
	WRITE_ONCE(idle->stopping, true);
	debugfs_remove_recursive(idle->debugfs);
	cancel_delayed_work_sync(&idle->work);
	pm_runtime_disable(&dcp->piodma->dev);
	if (idle->piodma_held)
		pm_runtime_put_noidle(&dcp->piodma->dev);
	/* Keep an idle engine idle on removal; never attempt an untested recovery. */
	of_node_put(idle->report_node);
	of_node_put(idle->sys_node);
	of_node_put(idle->fe_node);
	of_node_put(idle->cpu_node);
}

void dcp_retirement_fini(struct apple_dcp *dcp)
{
	if (!dcp->retirement)
		return;
	pm_runtime_disable(dcp->dev);
	if (dcp->retirement->pm_held)
		pm_runtime_put_noidle(dcp->dev);
	dcp->retirement = NULL;
}
