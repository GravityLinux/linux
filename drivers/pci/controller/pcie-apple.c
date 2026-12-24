// SPDX-License-Identifier: GPL-2.0
/*
 * PCIe host bridge driver for Apple system-on-chips.
 *
 * The HW is ECAM compliant, so once the controller is initialized,
 * the driver mostly deals MSI mapping and handling of per-port
 * interrupts (INTx, management and error signals).
 *
 * Initialization requires enabling power and clocks, along with a
 * number of register pokes.
 *
 * Copyright (C) 2021 Alyssa Rosenzweig <alyssa@rosenzweig.io>
 * Copyright (C) 2021 Google LLC
 * Copyright (C) 2021 Corellium LLC
 * Copyright (C) 2021 Mark Kettenis <kettenis@openbsd.org>
 *
 * Author: Alyssa Rosenzweig <alyssa@rosenzweig.io>
 * Author: Marc Zyngier <maz@kernel.org>
 */

#include <linux/bitfield.h>
#include <linux/gpio/consumer.h>
#include <linux/kernel.h>
#include <linux/iopoll.h>
#include <linux/irqchip/chained_irq.h>
#include <linux/irqchip/irq-msi-lib.h>
#include <linux/irqdomain.h>
#include <linux/list.h>
#include <linux/module.h>
#include <linux/msi.h>
#include <linux/of_irq.h>
#include <linux/pci-ecam.h>
#include <linux/pci-pwrctrl.h>
#include <linux/soc/apple/tunable.h>
#include <linux/workqueue.h>

#include "../pci.h"
#include "pci-host-common.h"

static int link_up_timeout = 500;
module_param(link_up_timeout, int, 0644);
MODULE_PARM_DESC(link_up_timeout, "PCIe link training timeout in milliseconds");

/* T8103 (original M1) and related SoCs */
#define CORE_RC_PHYIF_CTL		0x00024
#define   CORE_RC_PHYIF_CTL_RUN		BIT(0)
#define CORE_RC_PHYIF_STAT		0x00028
#define   CORE_RC_PHYIF_STAT_REFCLK	BIT(4)
#define CORE_RC_CTL			0x00050
#define   CORE_RC_CTL_RUN		BIT(0)
#define CORE_RC_STAT			0x00058
#define   CORE_RC_STAT_READY		BIT(0)
#define CORE_FABRIC_STAT		0x04000
#define   CORE_FABRIC_STAT_MASK		0x001F001F

#define CORE_PHY_DEFAULT_BASE(port)	(0x84000 + 0x4000 * (port))

#define PHY_LANE_CFG			0x00000
#define   PHY_LANE_CFG_REFCLK0REQ	BIT(0)
#define   PHY_LANE_CFG_REFCLK1REQ	BIT(1)
#define   PHY_LANE_CFG_REFCLK0ACK	BIT(2)
#define   PHY_LANE_CFG_REFCLK1ACK	BIT(3)
#define   PHY_LANE_CFG_RESET		BIT(4)
#define   PHY_LANE_CFG_REFCLKEN		(BIT(9) | BIT(10))
#define   PHY_LANE_CFG_REFCLKCGEN	(BIT(30) | BIT(31))
/* Only bit31 of the legacy gate-control pair is qualified on T8142.
 * Its individual gate function remains unqualified; preserve that limit.
 */
#define   PHY_LANE_CFG_T8142_CONTROL	BIT(31)
#define PHY_LANE_CTL			0x00004
#define   PHY_LANE_CTL_CFGACC		BIT(15)

#define PORT_LTSSMCTL			0x00080
#define   PORT_LTSSMCTL_START		BIT(0)
#define PORT_QUIESCE			0x00088
#define   PORT_QUIESCE_REQUEST		BIT(0)
#define   PORT_QUIESCE_COMPLETE		BIT(4) /* W1C */
#define PORT_INTSTAT			0x00100
#define   PORT_INT_TUNNEL_ERR		31
#define   PORT_INT_CPL_TIMEOUT		23
#define   PORT_INT_RID2SID_MAPERR	22
#define   PORT_INT_CPL_ABORT		21
#define   PORT_INT_MSI_BAD_DATA		19
#define   PORT_INT_MSI_ERR		18
#define   PORT_INT_REQADDR_GT32		17
#define   PORT_INT_AF_TIMEOUT		15
#define   PORT_INT_LINK_DOWN		14
#define   PORT_INT_LINK_UP		12
#define   PORT_INT_LINK_BWMGMT		11
#define   PORT_INT_AER_MASK		(15 << 4)
#define   PORT_INT_PORT_ERR		4
#define   PORT_INT_INTx(i)		i
#define   PORT_INT_INTx_MASK		15
#define PORT_INTMSK			0x00104
#define PORT_INTMSKSET			0x00108
#define PORT_INTMSKCLR			0x0010c
#define PORT_MSICFG			0x00124
#define   PORT_MSICFG_EN		BIT(0)
#define   PORT_MSICFG_L2MSINUM_SHIFT	4
#define PORT_MSIBASE			0x00128
#define   PORT_MSIBASE_1_SHIFT		16
#define PORT_MSIADDR			0x00168
#define PORT_LINKSTS			0x00208
#define   PORT_LINKSTS_UP		BIT(0)
#define   PORT_LINKSTS_BUSY		BIT(2)
#define PORT_LINKCMDSTS			0x00210
#define PORT_OUTS_NPREQS		0x00284
#define   PORT_OUTS_NPREQS_REQ		BIT(24)
#define   PORT_OUTS_NPREQS_CPL		BIT(16)
#define PORT_RXWR_FIFO			0x00288
#define   PORT_RXWR_FIFO_HDR		GENMASK(15, 10)
#define   PORT_RXWR_FIFO_DATA		GENMASK(9, 0)
#define PORT_RXRD_FIFO			0x0028C
#define   PORT_RXRD_FIFO_REQ		GENMASK(6, 0)
#define PORT_OUTS_CPLS			0x00290
#define   PORT_OUTS_CPLS_SHRD		GENMASK(14, 8)
#define   PORT_OUTS_CPLS_WAIT		GENMASK(6, 0)
#define PORT_APPCLK			0x00800
#define   PORT_APPCLK_EN		BIT(0)
#define   PORT_APPCLK_CGDIS		BIT(8)
#define PORT_STATUS			0x00804
#define   PORT_STATUS_READY		BIT(0)
#define PORT_REFCLK			0x00810
#define   PORT_REFCLK_EN		BIT(0)
#define   PORT_REFCLK_CGDIS		BIT(8)
#define PORT_PERST			0x00814
#define   PORT_PERST_OFF		BIT(0)
#define PORT_RID2SID			0x00828
#define   PORT_RID2SID_VALID		BIT(31)
#define   PORT_RID2SID_SID_SHIFT	16
#define   PORT_RID2SID_BUS_SHIFT	8
#define   PORT_RID2SID_DEV_SHIFT	3
#define   PORT_RID2SID_FUNC_SHIFT	0
#define PORT_OUTS_PREQS_HDR		0x00980
#define   PORT_OUTS_PREQS_HDR_MASK	GENMASK(9, 0)
#define PORT_OUTS_PREQS_DATA		0x00984
#define   PORT_OUTS_PREQS_DATA_MASK	GENMASK(15, 0)
#define PORT_TUNCTRL			0x00988
#define   PORT_TUNCTRL_PERST_ON		BIT(0)
#define   PORT_TUNCTRL_PERST_ACK_REQ	BIT(1)
#define PORT_TUNSTAT			0x0098c
#define   PORT_TUNSTAT_PERST_ON		BIT(0)
#define   PORT_TUNSTAT_PERST_ACK_PEND	BIT(1)
#define PORT_PREFMEM_ENABLE		0x00994
#define PORT_T8132_TUNNEL_GATE		0x01088
#define   PORT_T8132_TUNNEL_GATE_BLOCK	BIT(0)

/* T602x (M2-pro and co) */
#define PORT_T602X_MSIADDR	0x016c
#define PORT_T602X_MSIADDR_HI	0x0170
#define PORT_T602X_PERST	0x082c
#define PORT_T6050_PERST_PREP	BIT(16)
#define PORT_T6050_RESET_STAT	0x00a8
#define PORT_T6050_RESET_STAT_READY	BIT(0)
#define PORT_T602X_RID2SID	0x3000
#define PORT_T602X_MSIMAP	0x3800

#define PORT_MSIMAP_ENABLE	BIT(31)
#define PORT_MSIMAP_TARGET	GENMASK(7, 0)

/*
 * The doorbell address is set to 0xfffff000, which by convention
 * matches what MacOS does, and it is possible to use any other
 * address (in the bottom 4GB, as the base register is only 32bit).
 * However, it has to be excluded from the IOVA range, and the DART
 * driver has to know about it.
 */
#define DOORBELL_ADDR		CONFIG_PCIE_APPLE_MSI_DOORBELL_ADDR

/* AXI automatic-idle permission, shared with the T8132 ANS interface. */
#define AXI_IDLE_CTRL		0x108
#define AXI_IDLE_ENABLE		BIT(0)

struct apple_pcie_port;
static int apple_pcie_t8142_reset_port(struct apple_pcie_port *port,
				      struct pci_dev *root);

struct hw_info {
	bool tunneled;
	u32 phy_lane_ctl;
	u32 port_msiaddr;
	u32 port_msiaddr_hi;
	u32 port_refclk;
	u32 port_perst;
	u32 port_rid2sid;
	u32 port_msimap;
	u32 max_rid2sid;
	bool preserve_link;
	bool perst_handshake;
	int (*reset_port)(struct apple_pcie_port *port, struct pci_dev *root);
};

static const struct hw_info t8103_hw = {
	.phy_lane_ctl		= PHY_LANE_CTL,
	.port_msiaddr		= PORT_MSIADDR,
	.port_msiaddr_hi	= 0,
	.port_refclk		= PORT_REFCLK,
	.port_perst		= PORT_PERST,
	.port_rid2sid		= PORT_RID2SID,
	.port_msimap		= 0,
	.max_rid2sid		= 64,
};

static const struct hw_info t602x_hw = {
	.phy_lane_ctl		= 0,
	.port_msiaddr		= PORT_T602X_MSIADDR,
	.port_msiaddr_hi	= PORT_T602X_MSIADDR_HI,
	.port_refclk		= 0,
	.port_perst		= PORT_T602X_PERST,
	.port_rid2sid		= PORT_T602X_RID2SID,
	.port_msimap		= PORT_T602X_MSIMAP,
	/* 16 on t602x, guess for autodetect on future HW */
	.max_rid2sid		= 512,
};

/* T8132's tunneled port retains the original port register layout. */
static const struct hw_info t8132_tunnel_hw = {
	.tunneled = true,
	.port_msiaddr = PORT_MSIADDR,
	.port_msiaddr_hi = PORT_MSIADDR + 4,
	.port_perst = PORT_PERST,
	.port_rid2sid = PORT_RID2SID,
	.port_msimap = PORT_T602X_MSIMAP,
	.max_rid2sid = 256,
};

/* T8142 retains the T602x MSI and requester-routing register layout.
 * Firmware prepares the initial link; Linux owns subsequent port resets,
 * MSI allocation, interrupt handling and RID/SID routing.
 */
static const struct hw_info t8142_hw = {
	.port_msiaddr		= PORT_T602X_MSIADDR,
	.port_msiaddr_hi		= PORT_T602X_MSIADDR_HI,
	.port_perst		= PORT_T602X_PERST,
	.port_rid2sid		= PORT_T602X_RID2SID,
	.port_msimap		= PORT_T602X_MSIMAP,
	.max_rid2sid		= 512,
	.perst_handshake	= true,
	.reset_port		= apple_pcie_t8142_reset_port,
};

static const struct hw_info t6050_hw = {
	.port_msiaddr		= PORT_T602X_MSIADDR,
	.port_msiaddr_hi		= PORT_T602X_MSIADDR_HI,
	.port_perst		= PORT_T602X_PERST,
	.port_rid2sid		= PORT_T602X_RID2SID,
	.port_msimap		= PORT_T602X_MSIMAP,
	.max_rid2sid		= 512,
	.perst_handshake	= true,
	.reset_port		= apple_pcie_t8142_reset_port,
};

struct apple_pcie {
	struct mutex		lock;
	struct device		*dev;
	void __iomem            *base;
	void __iomem		*axi;
	const struct hw_info	*hw;
	unsigned long		*bitmap;
	struct list_head	ports;
	struct completion	event;
	struct irq_fwspec	fwspec;
	u32			nvecs;
	u32			msi_vector_base;
	void __iomem		*config_base;
	struct delayed_work	rescan_work;
	bool			registered;
	bool			removing;
};

struct apple_pcie_port {
	raw_spinlock_t		lock;
	struct apple_pcie	*pcie;
	unsigned int		parent_irq;
	unsigned int		link_irqs[3];
	struct device_node	*np;
	void __iomem		*base;
	void __iomem		*phy;
	struct gpio_desc	*reset;
	struct irq_domain	*domain;
	struct list_head	entry;
	unsigned long		*sid_map;
	u32			*sid_vals;
	int			sid_map_sz;
	int			idx;
	u32			saved_intmsk;
	unsigned long		link_events;
	bool			recovering;
};

static void rmw_set(u32 set, void __iomem *addr)
{
	writel_relaxed(readl_relaxed(addr) | set, addr);
}

static void rmw_clear(u32 clr, void __iomem *addr)
{
	writel_relaxed(readl_relaxed(addr) & ~clr, addr);
}

static int apple_pcie_t8142_reset_port(struct apple_pcie_port *port,
				      struct pci_dev *root)
{
	void __iomem *base = port->base, *phy = port->phy + PHY_LANE_CFG;
	u32 stat, buses, mask;
	int ret;

	/* Firmware personality changes must remove the old endpoint first.
	 * No live consumer may retain DMA or a requester mapping during reset.
	 */
	if (!port->reset)
		return -EINVAL;
	if (!bitmap_empty(port->sid_map, port->sid_map_sz))
		return -EBUSY;

	pci_read_config_dword(root, PCI_PRIMARY_BUS, &buses);
	pci_write_config_word(root, PCI_COMMAND, 0);
	pci_write_config_dword(root, PCI_PRIMARY_BUS, 0);
	mask = readl(base + PORT_INTMSK);
	writel(~0, base + PORT_INTMSK);
	readl(base + PORT_INTMSK);
	synchronize_irq(port->parent_irq);

	rmw_set(PORT_APPCLK_CGDIS, base + PORT_APPCLK);
	/* Request/status handshake isolated by direct211; no opaque preset.
	 * Bit8 is unnecessary. Exact in-flight traffic gating is unqualified.
	 */
	writel(PORT_QUIESCE_COMPLETE, base + PORT_QUIESCE);
	writel(PORT_QUIESCE_REQUEST, base + PORT_QUIESCE);
	ret = readl_poll_timeout(base + PORT_QUIESCE, stat,
				 stat & PORT_QUIESCE_COMPLETE, 100, 250000);
	if (ret)
		goto out;
	ret = gpiod_direction_output(port->reset, 1);
	if (ret)
		goto out;
	rmw_clear(PHY_LANE_CFG_T8142_CONTROL, phy);
	if (port->pcie->hw->perst_handshake)
		rmw_set(PORT_T6050_PERST_PREP, base + PORT_T602X_PERST);
	rmw_clear(PORT_PERST_OFF, base + PORT_T602X_PERST);
	rmw_clear(PHY_LANE_CFG_REFCLKEN, phy);
	rmw_set(PHY_LANE_CFG_RESET, phy);
	rmw_clear(PHY_LANE_CFG_REFCLK0REQ, phy);
	ret = readl_poll_timeout(phy, stat, !(stat & PHY_LANE_CFG_REFCLK0ACK),
				 100, 250000);
	if (ret)
		goto out;
	rmw_clear(PHY_LANE_CFG_REFCLK1REQ, phy);
	ret = readl_poll_timeout(phy, stat, !(stat & PHY_LANE_CFG_REFCLK1ACK),
				 100, 250000);
	if (ret)
		goto out;
	rmw_clear(PORT_APPCLK_EN, base + PORT_APPCLK);
	ret = readl_poll_timeout(base + PORT_STATUS, stat,
				 !(stat & PORT_STATUS_READY), 100, 250000);
	if (ret)
		goto out;
	rmw_set(PORT_APPCLK_EN, base + PORT_APPCLK);
	rmw_set(PORT_PERST_OFF, base + PORT_T602X_PERST);
	if (port->pcie->hw->perst_handshake) {
		ret = readl_poll_timeout(base + PORT_T6050_RESET_STAT, stat,
					 stat & PORT_T6050_RESET_STAT_READY,
					 100, 250000);
		if (ret)
			goto out;
		rmw_clear(PORT_T6050_PERST_PREP, base + PORT_T602X_PERST);
	}
	ret = readl_poll_timeout(base + PORT_STATUS, stat,
				 stat & PORT_STATUS_READY, 100, 250000);
	if (ret)
		goto out;
	rmw_clear(PORT_APPCLK_CGDIS, base + PORT_APPCLK);
	ret = readl_poll_timeout(base + PORT_LINKSTS, stat,
				 !(stat & PORT_LINKSTS_BUSY), 100, 250000);
	if (ret)
		goto out;
	writel(PORT_QUIESCE_COMPLETE, base + PORT_QUIESCE);
	pci_write_config_dword(root, PCI_PRIMARY_BUS, buses);
	msleep(100);
	rmw_set(PHY_LANE_CFG_REFCLK0REQ, phy);
	ret = readl_poll_timeout(phy, stat, stat & PHY_LANE_CFG_REFCLK0ACK,
				 100, 250000);
	if (ret)
		goto out;
	rmw_set(PHY_LANE_CFG_REFCLK1REQ, phy);
	ret = readl_poll_timeout(phy, stat, stat & PHY_LANE_CFG_REFCLK1ACK,
				 100, 250000);
	if (ret)
		goto out;
	rmw_clear(PHY_LANE_CFG_RESET, phy);
	rmw_set(PHY_LANE_CFG_REFCLKEN, phy);
	gpiod_set_value_cansleep(port->reset, 0);
	rmw_set(PORT_LTSSMCTL_START, base + PORT_LTSSMCTL);
	rmw_set(PHY_LANE_CFG_T8142_CONTROL, phy);
	/* UP remains latched in failed GPIO-only resets; BUSY must clear too. */
	ret = readl_poll_timeout(base + PORT_LINKSTS, stat,
				 (stat & (PORT_LINKSTS_UP | PORT_LINKSTS_BUSY)) ==
				 PORT_LINKSTS_UP, 100, 3000000);
	if (!ret)
		msleep(100);
out:
	/* These resets preserve all MSI/RID register contents (Linux207/216).
	 * Keep their software ownership and only clear transient port events.
	 */
	writel(~0, base + PORT_INTSTAT);
	writel(mask, base + PORT_INTMSK);
	if (ret)
		dev_err(port->pcie->dev, "%pOF reset failed: %d\n", port->np, ret);
	return ret;
}

static int apple_pcie_reset_root_port(struct pci_host_bridge *bridge,
				      struct pci_dev *root)
{
	struct apple_pcie *pcie = pci_host_bridge_priv(bridge);
	struct apple_pcie_port *port;

	guard(mutex)(&pcie->lock);
	list_for_each_entry(port, &pcie->ports, entry) {
		if (port->idx == PCI_SLOT(root->devfn))
			return pcie->hw->reset_port(port, root);
	}
	return -ENODEV;
}

static void apple_msi_compose_msg(struct irq_data *data, struct msi_msg *msg)
{
	struct apple_pcie *pcie = irq_data_get_irq_chip_data(data);

	msg->address_hi = upper_32_bits(DOORBELL_ADDR);
	msg->address_lo = lower_32_bits(DOORBELL_ADDR);

	msg->data = data->hwirq + pcie->msi_vector_base;
}

static struct irq_chip apple_msi_bottom_chip = {
	.name			= "MSI",
	.irq_mask		= irq_chip_mask_parent,
	.irq_unmask		= irq_chip_unmask_parent,
	.irq_eoi		= irq_chip_eoi_parent,
	.irq_set_affinity	= irq_chip_set_affinity_parent,
	.irq_set_type		= irq_chip_set_type_parent,
	.irq_compose_msi_msg	= apple_msi_compose_msg,
};

static int apple_msi_domain_alloc(struct irq_domain *domain, unsigned int virq,
				  unsigned int nr_irqs, void *args)
{
	struct apple_pcie *pcie = domain->host_data;
	struct irq_fwspec fwspec = pcie->fwspec;
	unsigned int i;
	int ret, hwirq;

	mutex_lock(&pcie->lock);

	hwirq = bitmap_find_free_region(pcie->bitmap, pcie->nvecs,
					order_base_2(nr_irqs));

	mutex_unlock(&pcie->lock);

	if (hwirq < 0)
		return -ENOSPC;

	fwspec.param[fwspec.param_count - 2] += hwirq;

	ret = irq_domain_alloc_irqs_parent(domain, virq, nr_irqs, &fwspec);
	if (ret)
		return ret;

	for (i = 0; i < nr_irqs; i++) {
		irq_domain_set_hwirq_and_chip(domain, virq + i, hwirq + i,
					      &apple_msi_bottom_chip, pcie);
	}

	return 0;
}

static void apple_msi_domain_free(struct irq_domain *domain, unsigned int virq,
				  unsigned int nr_irqs)
{
	struct irq_data *d = irq_domain_get_irq_data(domain, virq);
	struct apple_pcie *pcie = domain->host_data;

	mutex_lock(&pcie->lock);

	bitmap_release_region(pcie->bitmap, d->hwirq, order_base_2(nr_irqs));

	mutex_unlock(&pcie->lock);
}

static const struct irq_domain_ops apple_msi_domain_ops = {
	.alloc	= apple_msi_domain_alloc,
	.free	= apple_msi_domain_free,
};

static void apple_port_irq_mask(struct irq_data *data)
{
	struct apple_pcie_port *port = irq_data_get_irq_chip_data(data);

	guard(raw_spinlock_irqsave)(&port->lock);
	rmw_set(BIT(data->hwirq), port->base + PORT_INTMSK);
}

static void apple_port_irq_unmask(struct irq_data *data)
{
	struct apple_pcie_port *port = irq_data_get_irq_chip_data(data);

	guard(raw_spinlock_irqsave)(&port->lock);
	rmw_clear(BIT(data->hwirq), port->base + PORT_INTMSK);
}

static bool hwirq_is_intx(unsigned int hwirq)
{
	return BIT(hwirq) & PORT_INT_INTx_MASK;
}

static void apple_port_irq_ack(struct irq_data *data)
{
	struct apple_pcie_port *port = irq_data_get_irq_chip_data(data);

	if (!hwirq_is_intx(data->hwirq))
		writel_relaxed(BIT(data->hwirq), port->base + PORT_INTSTAT);
}

static int apple_port_irq_set_type(struct irq_data *data, unsigned int type)
{
	/*
	 * It doesn't seem that there is any way to configure the
	 * trigger, so assume INTx have to be level (as per the spec),
	 * and the rest is edge (which looks likely).
	 */
	if (hwirq_is_intx(data->hwirq) ^ !!(type & IRQ_TYPE_LEVEL_MASK))
		return -EINVAL;

	irqd_set_trigger_type(data, type);
	return 0;
}

static struct irq_chip apple_port_irqchip = {
	.name		= "PCIe",
	.irq_ack	= apple_port_irq_ack,
	.irq_mask	= apple_port_irq_mask,
	.irq_unmask	= apple_port_irq_unmask,
	.irq_set_type	= apple_port_irq_set_type,
};

static int apple_port_irq_domain_alloc(struct irq_domain *domain,
				       unsigned int virq, unsigned int nr_irqs,
				       void *args)
{
	struct apple_pcie_port *port = domain->host_data;
	struct irq_fwspec *fwspec = args;
	int i;

	for (i = 0; i < nr_irqs; i++) {
		irq_flow_handler_t flow = handle_edge_irq;
		unsigned int type = IRQ_TYPE_EDGE_RISING;

		if (hwirq_is_intx(fwspec->param[0] + i)) {
			flow = handle_level_irq;
			type = IRQ_TYPE_LEVEL_HIGH;
		}

		irq_domain_set_info(domain, virq + i, fwspec->param[0] + i,
				    &apple_port_irqchip, port, flow,
				    NULL, NULL);

		irq_set_irq_type(virq + i, type);
	}

	return 0;
}

static void apple_port_irq_domain_free(struct irq_domain *domain,
				       unsigned int virq, unsigned int nr_irqs)
{
	int i;

	for (i = 0; i < nr_irqs; i++) {
		struct irq_data *d = irq_domain_get_irq_data(domain, virq + i);

		irq_set_handler(virq + i, NULL);
		irq_domain_reset_irq_data(d);
	}
}

static const struct irq_domain_ops apple_port_irq_domain_ops = {
	.translate	= irq_domain_translate_onecell,
	.alloc		= apple_port_irq_domain_alloc,
	.free		= apple_port_irq_domain_free,
};

static void apple_port_irq_handler(struct irq_desc *desc)
{
	struct apple_pcie_port *port = irq_desc_get_handler_data(desc);
	struct irq_chip *chip = irq_desc_get_chip(desc);
	unsigned long stat;
	int i;

	chained_irq_enter(chip, desc);

	stat = readl_relaxed(port->base + PORT_INTSTAT);
	stat &= ~readl_relaxed(port->base + PORT_INTMSK);

	for_each_set_bit(i, &stat, 32)
		generic_handle_domain_irq(port->domain, i);

	chained_irq_exit(chip, desc);
}

static void apple_pcie_port_cleanup(void *data)
{
	struct apple_pcie_port *port = data;
	int i;

	writel(~0U, port->base + PORT_INTMSK);
	for (i = 0; i < ARRAY_SIZE(port->link_irqs); i++) {
		if (port->link_irqs[i]) {
			free_irq(port->link_irqs[i], port);
			irq_dispose_mapping(port->link_irqs[i]);
		}
	}
	irq_set_chained_handler_and_data(port->parent_irq, NULL, NULL);
	synchronize_irq(port->parent_irq);
	irq_dispose_mapping(port->parent_irq);
	irq_domain_remove(port->domain);
}

static void apple_pcie_port_configure_msi(struct apple_pcie_port *port)
{
	struct apple_pcie *pcie = port->pcie;
	u32 val = 0;

	/* Configure MSI base address */
	BUILD_BUG_ON(upper_32_bits(DOORBELL_ADDR));
	writel_relaxed(lower_32_bits(DOORBELL_ADDR),
		       port->base + pcie->hw->port_msiaddr);
	if (pcie->hw->port_msiaddr_hi)
		writel_relaxed(0, port->base + pcie->hw->port_msiaddr_hi);

	/* Enable MSIs, shared between all ports */
	if (pcie->hw->port_msimap) {
		for (int i = 0; i < pcie->nvecs; i++) {
			u32 vector = pcie->msi_vector_base + i;

			writel_relaxed(FIELD_PREP(PORT_MSIMAP_TARGET, vector) |
				       PORT_MSIMAP_ENABLE,
				       port->base + pcie->hw->port_msimap + 4 * vector);
		}
	} else {
		writel_relaxed(0, port->base + PORT_MSIBASE);
		val = ilog2(pcie->nvecs) << PORT_MSICFG_L2MSINUM_SHIFT;
	}

	writel_relaxed(val | PORT_MSICFG_EN, port->base + PORT_MSICFG);
}

static int apple_pcie_port_setup_irq(struct apple_pcie_port *port)
{
	struct fwnode_handle *fwnode = &port->np->fwnode;
	struct apple_pcie *pcie = port->pcie;
	unsigned int irq;

	/* FIXME: consider moving each interrupt under each port */
	irq = irq_of_parse_and_map(to_of_node(dev_fwnode(port->pcie->dev)),
				   port->idx);
	if (!irq)
		return -ENXIO;

	port->domain = irq_domain_create_linear(fwnode, 32,
						&apple_port_irq_domain_ops,
						port);
	if (!port->domain)
		return -ENOMEM;

	/* Disable all interrupts */
	writel_relaxed(~0, port->base + PORT_INTMSK);
	writel_relaxed(~0, port->base + PORT_INTSTAT);
	writel_relaxed(~0, port->base + PORT_LINKCMDSTS);

	irq_set_chained_handler_and_data(irq, apple_port_irq_handler, port);
	port->parent_irq = irq;
	if (pcie->hw->tunneled) {
		int ret = devm_add_action_or_reset(pcie->dev, apple_pcie_port_cleanup, port);

		if (ret)
			return ret;
	}

	apple_pcie_port_configure_msi(port);
	return 0;
}

static irqreturn_t apple_pcie_port_irq(int irq, void *data)
{
	struct apple_pcie_port *port = data;
	unsigned int hwirq = irq_domain_get_irq_data(port->domain, irq)->hwirq;

	switch (hwirq) {
	case PORT_INT_LINK_UP:
		dev_info_ratelimited(port->pcie->dev, "Link up on %pOF\n",
				     port->np);
		complete_all(&port->pcie->event);
		set_bit(PORT_INT_LINK_UP, &port->link_events);
		if (port->pcie->hw->tunneled && READ_ONCE(port->pcie->registered) &&
		    !READ_ONCE(port->pcie->removing))
			mod_delayed_work(system_wq, &port->pcie->rescan_work,
					 msecs_to_jiffies(100));
		break;
	case PORT_INT_TUNNEL_ERR:
	case PORT_INT_LINK_DOWN:
		if (!READ_ONCE(port->recovering))
			dev_info_ratelimited(port->pcie->dev, "Link down on %pOF\n",
					     port->np);
		if (port->pcie->hw->tunneled) {
			set_bit(PORT_INT_LINK_DOWN, &port->link_events);
			if (READ_ONCE(port->pcie->registered) &&
			    !READ_ONCE(port->pcie->removing))
				mod_delayed_work(system_wq, &port->pcie->rescan_work,
						 hwirq == PORT_INT_TUNNEL_ERR ? 0 : HZ);
		}
		break;
	default:
		return IRQ_NONE;
	}

	return IRQ_HANDLED;
}

static int apple_pcie_port_register_irqs(struct apple_pcie_port *port)
{
	static struct {
		unsigned int	hwirq;
		const char	*name;
	} port_irqs[] = {
		{ PORT_INT_LINK_UP,	"Link up",	},
		{ PORT_INT_LINK_DOWN,	"Link down",	},
		{ PORT_INT_TUNNEL_ERR,	"Tunnel error",	},
	};
	int i;

	for (i = 0; i < ARRAY_SIZE(port_irqs); i++) {
		struct irq_fwspec fwspec = {
			.fwnode		= &port->np->fwnode,
			.param_count	= 1,
			.param		= {
				[0]	= port_irqs[i].hwirq,
			},
		};
		unsigned int irq;
		int ret;

		if (port_irqs[i].hwirq == PORT_INT_TUNNEL_ERR &&
		    !port->pcie->hw->tunneled)
			continue;

		irq = irq_domain_alloc_irqs(port->domain, 1, NUMA_NO_NODE,
					    &fwspec);
		if (WARN_ON(!irq))
			continue;

		ret = request_irq(irq, apple_pcie_port_irq, 0,
				  port_irqs[i].name, port);
		if (ret) {
			irq_dispose_mapping(irq);
			return ret;
		}
		port->link_irqs[i] = irq;
	}

	return 0;
}

static int apple_pcie_setup_refclk(struct apple_pcie *pcie,
				   struct apple_pcie_port *port)
{
	u32 stat;
	int res;

	if (pcie->hw->phy_lane_ctl)
		rmw_set(PHY_LANE_CTL_CFGACC, port->phy + pcie->hw->phy_lane_ctl);

	rmw_set(PHY_LANE_CFG_REFCLK0REQ, port->phy + PHY_LANE_CFG);

	res = readl_relaxed_poll_timeout(port->phy + PHY_LANE_CFG,
					 stat, stat & PHY_LANE_CFG_REFCLK0ACK,
					 100, 50000);
	if (res < 0)
		return res;

	rmw_set(PHY_LANE_CFG_REFCLK1REQ, port->phy + PHY_LANE_CFG);
	res = readl_relaxed_poll_timeout(port->phy + PHY_LANE_CFG,
					 stat, stat & PHY_LANE_CFG_REFCLK1ACK,
					 100, 50000);

	if (res < 0)
		return res;

	if (pcie->hw->phy_lane_ctl)
		rmw_clear(PHY_LANE_CTL_CFGACC, port->phy + pcie->hw->phy_lane_ctl);

	rmw_set(PHY_LANE_CFG_REFCLKEN, port->phy + PHY_LANE_CFG);

	if (pcie->hw->port_refclk)
		rmw_set(PORT_REFCLK_EN, port->base + pcie->hw->port_refclk);

	return 0;
}

static void __iomem *port_rid2sid_addr(struct apple_pcie_port *port, int idx)
{
	return port->base + port->pcie->hw->port_rid2sid + 4 * idx;
}

static u32 apple_pcie_rid2sid_write(struct apple_pcie_port *port,
				    int idx, u32 val)
{
	writel_relaxed(val, port_rid2sid_addr(port, idx));
	/* Read back to ensure completion of the write */
	return readl_relaxed(port_rid2sid_addr(port, idx));
}

static int apple_pcie_setup_link(struct apple_pcie *pcie,
				 struct apple_pcie_port *port,
				 struct device_node *np)
{
#define MAX_AUX_PERST 3
	struct gpio_desc *aux_reset[MAX_AUX_PERST] = { NULL };
	u32 num_aux_resets = 0;
	struct gpio_desc *reset, *pwren = NULL;
	u32 stat;
	int ret;

	/*
	 * Assert PERST# and configure the pin as output.
	 * The Aquantia AQC113 10GB nic used desktop macs is sensitive to
	 * deasserting it without prior clock setup.
	 * Observed on M1 Max/Ultra Mac Studios under m1n1's hypervisor.
	 */
	if (port->reset) {
		reset = port->reset;
		ret = gpiod_direction_output(reset, 1);
		if (ret)
			return ret;
	} else {
		reset = devm_fwnode_gpiod_get(pcie->dev, of_fwnode_handle(np), "reset",
					      GPIOD_OUT_HIGH, "PERST#");
		if (IS_ERR(reset))
			return PTR_ERR(reset);
		port->reset = reset;
	}
	// HACK: use additional "reset-gpios" until pci-pwrctrl gains PERST# support.
	for (u32 idx = 0; idx < MAX_AUX_PERST; idx++) {
		aux_reset[idx] = devm_fwnode_gpiod_get_index(pcie->dev,
							     of_fwnode_handle(np),
							     "reset", idx + 1,
							     GPIOD_OUT_HIGH,
							     "PERST#");
		if (IS_ERR(aux_reset[idx])) {
			if (PTR_ERR(aux_reset[idx]) == -ENOENT)
				break;
			else
				return PTR_ERR(aux_reset[idx]);
		}
		num_aux_resets++;
	}
	dev_info(pcie->dev, "Using %u auxiliary PERST#\n", num_aux_resets);

	pwren = devm_fwnode_gpiod_get(pcie->dev, of_fwnode_handle(np), "pwren",
					    GPIOD_ASIS, "PWREN");
	if (IS_ERR(pwren)) {
		if (PTR_ERR(pwren) == -ENOENT)
			pwren = NULL;
		else
			return PTR_ERR(pwren);
	}

	rmw_set(PORT_APPCLK_EN, port->base + PORT_APPCLK);

	/* Assert PERST# before setting up the clock */
	gpiod_set_value_cansleep(reset, 1);
	for (u32 idx = 0; idx < num_aux_resets; idx++)
		gpiod_set_value_cansleep(aux_reset[idx], 1);

	/* Power-cycle the device if required */
	if (pwren) {
		gpiod_set_value_cansleep(pwren, 0);
		msleep(100);
		gpiod_set_value_cansleep(pwren, 1);
	}

	ret = apple_pcie_setup_refclk(pcie, port);
	if (ret < 0)
		return ret;

	/*
	 * The minimal Tperst-clk value is 100us (PCIe CEM r5.0, 2.9.2)
	 * If powering up, the minimal Tpvperl is 100ms
	 */
	if (pwren)
		msleep(100);
	else
		usleep_range(100, 200);

	/* Deassert PERST# */
	rmw_set(PORT_PERST_OFF, port->base + pcie->hw->port_perst);
	gpiod_set_value_cansleep(reset, 0);
	for (u32 idx = 0; idx < num_aux_resets; idx++)
		gpiod_set_value_cansleep(aux_reset[idx], 0);

	/* Wait for 100ms after PERST# deassertion (PCIe r5.0, 6.6.1) */
	msleep(100);

	ret = readl_relaxed_poll_timeout(port->base + PORT_STATUS, stat,
					 stat & PORT_STATUS_READY, 100, 250000);
	if (ret < 0) {
		dev_err(pcie->dev, "port %pOF ready wait timeout\n", np);
		return ret;
	}

	return 0;
}

static int apple_pcie_apply_tunable(struct apple_pcie *pcie,
				    struct device_node *np, const char *property,
				    const char *resource, void __iomem *base)
{
	struct platform_device *pdev = to_platform_device(pcie->dev);
	struct resource *res = platform_get_resource_byname(pdev, IORESOURCE_MEM, resource);
	struct apple_tunable *tunable;

	if (!res)
		return -EINVAL;
	if (!base) {
		base = devm_ioremap_resource(pcie->dev, res);
		if (IS_ERR(base))
			return PTR_ERR(base);
	}
	tunable = devm_apple_tunable_parse(pcie->dev, np, property, res);
	if (IS_ERR(tunable))
		return dev_err_probe(pcie->dev, PTR_ERR(tunable),
				     "%s missing or invalid\n", property);
	apple_tunable_apply(base, tunable);
	return 0;
}

static int apple_pcie_tunnel_setup_link(struct apple_pcie *pcie,
					 struct apple_pcie_port *port)
{
	struct platform_device *pdev = to_platform_device(pcie->dev);
	void __iomem *ltssm, *intr2axi;
	u32 status;
	int ret;

	ltssm = devm_platform_ioremap_resource_byname(pdev, "ltssm");
	if (IS_ERR(ltssm))
		return PTR_ERR(ltssm);
	intr2axi = devm_platform_ioremap_resource_byname(pdev, "intr2axi");
	if (IS_ERR(intr2axi))
		return PTR_ERR(intr2axi);

	/* The enclosing ACIO has already powered and clocked the tunnel fabric. */
	rmw_set(PORT_APPCLK_EN, port->base + PORT_APPCLK);
	rmw_clear(PORT_APPCLK_CGDIS, port->base + PORT_APPCLK);
	rmw_set(PORT_PERST_OFF, port->base + pcie->hw->port_perst);
	ret = readl_poll_timeout(port->base + PORT_STATUS, status,
				status != ~0U && (status & PORT_STATUS_READY), 100, 250000);
	if (ret)
		return dev_err_probe(pcie->dev, ret, "tunneled port not ready (%#x)\n", status);

	/* Auxiliary LTSSM initialization also used by m1n1's external-port setup. */
	writel(2, ltssm + 0x10);
	writel(4, ltssm + 0x1c);
	rmw_set(BIT(1), ltssm + 0x20);
	writel(1, ltssm + 0x14);

	/* DesignWare DBI read-only override is needed for the RC tunables. */
	rmw_set(BIT(0), pcie->config_base + 0x8bc);
	ret = apple_pcie_apply_tunable(pcie, pcie->dev->of_node,
				       "apple,tunable-rc", "config", pcie->config_base);
	rmw_clear(BIT(0), pcie->config_base + 0x8bc);
	if (ret)
		return ret;
	ret = apple_pcie_apply_tunable(pcie, port->np, "apple,tunable",
				       "port0", port->base);
	if (ret)
		return ret;

	writel(3, port->base + 0x4020);
	writel(1, intr2axi + 0x80);
	dev_dbg(pcie->dev, "tunnel init: link=%#x appclk=%#x gate=%#x perst=%#x\n",
		 readl(port->base + PORT_LINKSTS), readl(port->base + PORT_APPCLK),
		 readl(port->base + PORT_T8132_TUNNEL_GATE),
		 readl(port->base + pcie->hw->port_perst));
	return 0;
}

static int apple_pcie_setup_port(struct apple_pcie *pcie,
				 struct device_node *np)
{
	struct platform_device *platform = to_platform_device(pcie->dev);
	struct apple_pcie_port *port;
	struct resource *res;
	char name[16];
	u32 link_stat, idx;
	int ret, i;

	port = devm_kzalloc(pcie->dev, sizeof(*port), GFP_KERNEL);
	if (!port)
		return -ENOMEM;

	port->sid_map = devm_bitmap_zalloc(pcie->dev, pcie->hw->max_rid2sid, GFP_KERNEL);
	if (!port->sid_map)
		return -ENOMEM;
	port->sid_vals = devm_kcalloc(pcie->dev, pcie->hw->max_rid2sid,
				      sizeof(u32), GFP_KERNEL);
	if (!port->sid_vals)
		return -ENOMEM;

	ret = of_property_read_u32_index(np, "reg", 0, &idx);
	if (ret)
		return ret;

	/* Use the first reg entry to work out the port index */
	port->idx = idx >> 11;
	port->pcie = pcie;
	port->np = np;
	if (pcie->hw->preserve_link || pcie->hw->reset_port) {
		port->reset = devm_fwnode_gpiod_get(pcie->dev, of_fwnode_handle(np),
						  "reset", GPIOD_ASIS, "PERST#");
		if (IS_ERR(port->reset))
			return PTR_ERR(port->reset);
	}

	raw_spin_lock_init(&port->lock);

	snprintf(name, sizeof(name), "port%d", port->idx);
	res = platform_get_resource_byname(platform, IORESOURCE_MEM, name);
	if (!res)
		res = platform_get_resource(platform, IORESOURCE_MEM, port->idx + 2);

	port->base = devm_ioremap_resource(&platform->dev, res);
	if (IS_ERR(port->base))
		return PTR_ERR(port->base);

	if (!pcie->hw->tunneled) {
		snprintf(name, sizeof(name), "phy%d", port->idx);
		res = platform_get_resource_byname(platform, IORESOURCE_MEM, name);
		if (res)
			port->phy = devm_ioremap_resource(&platform->dev, res);
		else {
			if (pcie->hw->preserve_link || pcie->hw->reset_port)
				return dev_err_probe(pcie->dev, -EINVAL,
						     "missing %s resource\n", name);
			port->phy = pcie->base + CORE_PHY_DEFAULT_BASE(port->idx);
		}
		if (IS_ERR(port->phy))
			return PTR_ERR(port->phy);
	}
	if (pcie->hw->preserve_link) {
		link_stat = readl_relaxed(port->base + PORT_LINKSTS);
		if ((link_stat & (PORT_LINKSTS_UP | PORT_LINKSTS_BUSY)) != PORT_LINKSTS_UP)
			return dev_err_probe(pcie->dev, -ENOLINK,
					     "%pOF requires a firmware-trained link\n", np);
		goto setup_irq;
	}

	/* link might be already brought up by u-boot, skip setup then */
	link_stat = readl_relaxed(port->base + PORT_LINKSTS);
	if (!(link_stat & PORT_LINKSTS_UP)) {
		ret = pcie->hw->tunneled ? apple_pcie_tunnel_setup_link(pcie, port) :
			apple_pcie_setup_link(pcie, port, np);
		if (ret)
			return ret;
	}

	if (pcie->hw->port_refclk)
		rmw_clear(PORT_REFCLK_CGDIS, port->base + pcie->hw->port_refclk);
	else if (!pcie->hw->tunneled)
		rmw_set(PHY_LANE_CFG_REFCLKCGEN, port->phy + PHY_LANE_CFG);

	rmw_clear(PORT_APPCLK_CGDIS, port->base + PORT_APPCLK);

setup_irq:
	ret = apple_pcie_port_setup_irq(port);
	if (ret)
		return ret;

	/* Reset all RID/SID mappings, and check for RAZ/WI registers */
	for (i = 0; i < pcie->hw->max_rid2sid; i++) {
		if (apple_pcie_rid2sid_write(port, i, 0xbad1d) != 0xbad1d)
			break;
		apple_pcie_rid2sid_write(port, i, 0);
	}

	dev_dbg(pcie->dev, "%pOF: %d RID/SID mapping entries\n", np, i);

	port->sid_map_sz = i;

	list_add_tail(&port->entry, &pcie->ports);
	init_completion(&pcie->event);

	/* In the success path, we keep a reference to np around */
	of_node_get(np);

	ret = apple_pcie_port_register_irqs(port);
	if (ret)
		return ret;

	link_stat = readl_relaxed(port->base + PORT_LINKSTS);
	if (!(link_stat & PORT_LINKSTS_UP)) {
		unsigned long timeout, left;

		/* T8132 blocks the tunneled link until this gate is released. */
		if (pcie->hw->tunneled)
			rmw_clear(PORT_T8132_TUNNEL_GATE_BLOCK,
				  port->base + PORT_T8132_TUNNEL_GATE);
		/* start link training */
		writel_relaxed(PORT_LTSSMCTL_START, port->base + PORT_LTSSMCTL);

		/* Router discovery and retimer enumeration precede tunnel activation. */
		timeout = msecs_to_jiffies(pcie->hw->tunneled ?
					 max(link_up_timeout, 2000) : link_up_timeout);
		left = wait_for_completion_timeout(&pcie->event, timeout);
		if (!left)
			dev_warn(pcie->dev, "%pOF link didn't come up\n", np);
		else
			dev_info(pcie->dev, "%pOF link up after %ldms\n", np,
				 (timeout - left) * 1000 / HZ);

	}

	return 0;
}

static const struct msi_parent_ops apple_msi_parent_ops = {
	.supported_flags	= (MSI_GENERIC_FLAGS_MASK	|
				   MSI_FLAG_PCI_MSIX		|
				   MSI_FLAG_MULTI_PCI_MSI),
	.required_flags		= (MSI_FLAG_USE_DEF_DOM_OPS	|
				   MSI_FLAG_USE_DEF_CHIP_OPS	|
				   MSI_FLAG_PCI_MSI_MASK_PARENT),
	.chip_flags		= MSI_CHIP_FLAG_SET_EOI,
	.bus_select_token	= DOMAIN_BUS_PCI_MSI,
	.init_dev_msi_info	= msi_lib_init_dev_msi_info,
};

static void apple_pcie_msi_cleanup(void *data)
{
	irq_domain_remove(data);
}

static int apple_msi_init(struct apple_pcie *pcie)
{
	struct fwnode_handle *fwnode = dev_fwnode(pcie->dev);
	struct irq_domain_info info = {
		.fwnode		= fwnode,
		.ops		= &apple_msi_domain_ops,
		.size		= pcie->nvecs,
		.host_data	= pcie,
	};
	struct of_phandle_args args = {};
	struct irq_domain *domain;
	int ret;

	ret = of_parse_phandle_with_args(to_of_node(fwnode), "msi-ranges",
					 "#interrupt-cells", 0, &args);
	if (ret)
		return ret;

	ret = of_property_read_u32_index(to_of_node(fwnode), "msi-ranges",
					 args.args_count + 1, &pcie->nvecs);
	if (ret)
		return ret;

	of_phandle_args_to_fwspec(args.np, args.args, args.args_count,
				  &pcie->fwspec);

	pcie->bitmap = devm_bitmap_zalloc(pcie->dev, pcie->nvecs, GFP_KERNEL);
	if (!pcie->bitmap)
		return -ENOMEM;

	info.parent = irq_find_matching_fwspec(&pcie->fwspec, DOMAIN_BUS_WIRED);
	if (!info.parent) {
		dev_err(pcie->dev, "failed to find parent domain\n");
		return -ENXIO;
	}

	domain = msi_create_parent_irq_domain(&info, &apple_msi_parent_ops);
	if (!domain) {
		dev_err(pcie->dev, "failed to create IRQ domain\n");
		return -ENOMEM;
	}
	if (pcie->hw->tunneled)
		return devm_add_action_or_reset(pcie->dev, apple_pcie_msi_cleanup, domain);
	return 0;
}

static struct apple_pcie *apple_pcie_lookup(struct device *dev)
{
	return pci_host_bridge_priv(dev_get_drvdata(dev));
}

static struct apple_pcie_port *apple_pcie_get_port(struct pci_dev *pdev)
{
	struct pci_config_window *cfg = pdev->sysdata;
	struct apple_pcie *pcie;
	struct pci_dev *port_pdev;
	struct apple_pcie_port *port;

	pcie = apple_pcie_lookup(cfg->parent);
	if (WARN_ON(!pcie))
		return NULL;

	/* Find the root port this device is on */
	port_pdev = pcie_find_root_port(pdev);

	/* If finding the port itself, nothing to do */
	if (WARN_ON(!port_pdev) || pdev == port_pdev)
		return NULL;

	list_for_each_entry(port, &pcie->ports, entry) {
		if (port->idx == PCI_SLOT(port_pdev->devfn))
			return port;
	}

	return NULL;
}

static int apple_pcie_enable_device(struct pci_host_bridge *bridge, struct pci_dev *pdev)
{
	u32 sid, rid = pci_dev_id(pdev);
	struct apple_pcie_port *port;
	struct of_phandle_args iommu_spec = {};
	int idx, err;

	port = apple_pcie_get_port(pdev);
	if (!port)
		return 0;

	dev_dbg(&pdev->dev, "added to bus %s, index %d\n",
		pci_name(pdev->bus->self), port->idx);

	err = of_map_iommu_id(port->pcie->dev->of_node, rid, &iommu_spec);
	if (err)
		return err;

	of_node_put(iommu_spec.np);
	sid = iommu_spec.args[0];
	mutex_lock(&port->pcie->lock);

	idx = bitmap_find_free_region(port->sid_map, port->sid_map_sz, 0);
	if (idx >= 0) {
		u32 val = PORT_RID2SID_VALID |
			  (sid << PORT_RID2SID_SID_SHIFT) | rid;

		port->sid_vals[idx] = val;
		apple_pcie_rid2sid_write(port, idx, val);

		dev_dbg(&pdev->dev, "mapping RID%x to SID%x (index %d)\n",
			rid, sid, idx);
	}

	mutex_unlock(&port->pcie->lock);

	return idx >= 0 ? 0 : -ENOSPC;
}

static void apple_pcie_disable_device(struct pci_host_bridge *bridge, struct pci_dev *pdev)
{
	struct apple_pcie_port *port;
	u32 rid = pci_dev_id(pdev);
	int idx;

	port = apple_pcie_get_port(pdev);
	if (!port)
		return;

	mutex_lock(&port->pcie->lock);

	for_each_set_bit(idx, port->sid_map, port->sid_map_sz) {
		u32 val;

		val = readl_relaxed(port_rid2sid_addr(port, idx));
		if ((val & 0xffff) == rid) {
			port->sid_vals[idx] = 0;
			apple_pcie_rid2sid_write(port, idx, 0);
			bitmap_release_region(port->sid_map, idx, 0);
			dev_dbg(&pdev->dev, "Released %x (%d)\n", val, idx);
			break;
		}
	}

	mutex_unlock(&port->pcie->lock);
}

static int apple_pcie_init(struct pci_config_window *cfg)
{
	struct device *dev = cfg->parent;
	struct apple_pcie *pcie;
	int ret;

	pcie = apple_pcie_lookup(dev);
	if (WARN_ON(!pcie))
		return -ENOENT;

	pcie->config_base = cfg->win;
	if (pcie->hw->tunneled) {
		ret = apple_pcie_apply_tunable(pcie, dev->of_node,
					       "apple,tunable-debug", "debug", NULL);
		if (ret)
			return ret;
		ret = apple_pcie_apply_tunable(pcie, dev->of_node,
					       "apple,tunable-fabric", "fabric", NULL);
		if (ret)
			return ret;
		ret = apple_pcie_apply_tunable(pcie, dev->of_node,
					       "apple,tunable-pcie-adapter", "adapter", NULL);
		if (ret)
			return ret;
	}

	// Ensure all ports can be powered on before attempting initialization
	for_each_available_child_of_node_scoped(dev->of_node, of_port) {
		/* Preserve the trained T8142 link until its first owned reset. */
		if (pcie->hw->preserve_link)
			continue;
		ret = pci_pwrctrl_create_device(of_port, pcie->dev);
		if (ret) {
			dev_err(pcie->dev, "Failed to create pwrctrl device: %pe\n", ERR_PTR(ret));
			return ret;
		}

		ret = pci_pwrctrl_power_on_device(of_port);
		if (ret) {
			if (ret != -EPROBE_DEFER) {
				dev_err(pcie->dev,
					"Failed to power on device: %pe\n",
					ERR_PTR(ret));
				for_each_available_child_of_node_scoped(dev->of_node, of_port) {
					pci_pwrctrl_destroy_device(of_port);
				}
			}
			return ret;
		}
	}

	for_each_available_child_of_node_scoped(dev->of_node, of_port) {
		ret = apple_pcie_setup_port(pcie, of_port);
		if (ret) {
			dev_err(dev, "Port %pOF setup fail: %d\n", of_port, ret);
			return ret;
		}
	}

	return 0;
}

static const struct pci_ecam_ops apple_pcie_cfg_ecam_ops = {
	.init		= apple_pcie_init,
	.enable_device	= apple_pcie_enable_device,
	.disable_device	= apple_pcie_disable_device,
	.pci_ops	= {
		.map_bus	= pci_ecam_map_bus,
		.read		= pci_generic_config_read,
		.write		= pci_generic_config_write,
	}
};

static int apple_pcie_probe_port(struct device_node *np)
{
	struct gpio_desc *gd;

	/* check whether the GPPIO pin exists but leave it as is */
	gd = fwnode_gpiod_get_index(of_fwnode_handle(np), "reset", 0,
				    GPIOD_ASIS, "PERST#");
	if (IS_ERR(gd))
		return PTR_ERR(gd);

	gpiod_put(gd);

	gd = fwnode_gpiod_get_index(of_fwnode_handle(np), "pwren", 0,
				    GPIOD_ASIS, "PWREN");
	if (IS_ERR(gd)) {
		if (PTR_ERR(gd) != -ENOENT)
			return PTR_ERR(gd);
	} else {
		gpiod_put(gd);
	}

	return 0;
}

/* The caller holds the PCI rescan/remove lock. */
static void apple_pcie_remove_downstream(struct pci_bus *bus, bool lost)
{
	struct pci_dev *dev, *tmp;

	/* A lost tunnel cannot service the drivers' shutdown MMIO accesses. */
	if (lost)
		pci_walk_bus(bus, pci_dev_set_disconnected, NULL);
	list_for_each_entry_safe_reverse(dev, tmp, &bus->devices, bus_list) {
		pci_dev_get(dev);
		pci_stop_and_remove_bus_device(dev);
		pci_dev_put(dev);
	}
}

/*
 * The initial scan sized the tunneled root port's bus range for an empty
 * link. Give it the rest of the host's buses before scanning what the tunnel
 * brought, so a switch behind it can number its own buses. This assumes one
 * tunneled port per host; with more, the range would need splitting.
 */
static void apple_pcie_tunnel_widen_buses(struct pci_dev *root)
{
	struct pci_bus *bus = root->subordinate;
	int max = root->bus->busn_res.end;

	if (bus->busn_res.end >= max || pci_bus_update_busn_res_end(bus, max))
		return;
	pci_write_config_byte(root, PCI_SUBORDINATE_BUS, max);
}

static int apple_pcie_count_dev(struct pci_dev *pdev, void *data)
{
	(*(unsigned int *)data)++;
	return 0;
}

/*
 * Enumerate what the tunnel brought. Devices behind the tunnel often appear
 * in stages: a dock's switch can be scanned before the links on its own
 * downstream ports are up. Bridge windows that are already assigned cannot
 * grow in place, so a device found later behind a non-hotplug switch port
 * would get no space (and its driver fails to probe). When the hierarchy
 * changed, enumerate it afresh and size the root port's windows from the
 * host bridge apertures, which this one root port owns.
 */
static void apple_pcie_tunnel_rescan(struct pci_dev *root)
{
	struct pci_bus *bus = root->subordinate;
	unsigned int before = 0, after = 0;
	int i;

	pci_walk_bus(bus, apple_pcie_count_dev, &before);
	apple_pcie_tunnel_widen_buses(root);
	pci_scan_child_bus(bus);
	pci_walk_bus(bus, apple_pcie_count_dev, &after);

	if (after == before) {
		pci_assign_unassigned_bus_resources(bus);
		pci_bus_add_devices(bus);
		return;
	}

	if (before) {
		pci_info(root, "tunnel hierarchy grew, re-enumerating\n");
		apple_pcie_remove_downstream(bus, false);
		pci_scan_child_bus(bus);
	}

	for (i = PCI_BRIDGE_RESOURCES; i <= PCI_BRIDGE_RESOURCE_END; i++)
		pci_release_resource(root, i);
	/* Sizes the windows with room for the hotplug ports below, too. */
	pci_assign_unassigned_bridge_resources(root);
	pci_bus_add_devices(bus);
}

static void apple_pcie_rescan(struct work_struct *work)
{
	struct apple_pcie *pcie = container_of(to_delayed_work(work),
					       struct apple_pcie, rescan_work);
	struct pci_host_bridge *bridge = dev_get_drvdata(pcie->dev);
	struct apple_pcie_port *port;
	bool retry = false;

	if (READ_ONCE(pcie->removing))
		return;
	pci_lock_rescan_remove();
	list_for_each_entry(port, &pcie->ports, entry) {
		unsigned long events = xchg(&port->link_events, 0);
		struct pci_dev *root;

		root = pci_get_slot(bridge->bus, PCI_DEVFN(port->idx, 0));
		if (!root)
			continue;
		if (events & BIT(PORT_INT_LINK_DOWN)) {
			if (root->subordinate)
				apple_pcie_remove_downstream(root->subordinate, true);
			WRITE_ONCE(port->recovering, true);
		}

		/* LINKSTS can retain UP after a tunnel error; require a new IRQ. */
		if ((events & BIT(PORT_INT_LINK_UP)) &&
		    (readl(port->base + PORT_LTSSMCTL) & PORT_LTSSMCTL_START) &&
		    (readl(port->base + PORT_LINKSTS) & PORT_LINKSTS_UP)) {
			WRITE_ONCE(port->recovering, false);
			if (root->subordinate) {
				if (pcie->hw->tunneled)
					apple_pcie_tunnel_rescan(root);
				else
					pci_rescan_bus(root->subordinate);
			}
		}
		pci_dev_put(root);

		if (!port->recovering)
			continue;
		/*
		 * The error IRQ acknowledges the latched tunnel error before we
		 * restart training. Training can time out while unauthorized, so
		 * retry until a subsequent link-up IRQ permits enumeration.
		 */
		if (!(readl(port->base + PORT_LTSSMCTL) & PORT_LTSSMCTL_START))
			writel(PORT_LTSSMCTL_START, port->base + PORT_LTSSMCTL);
		retry = true;
	}
	pci_unlock_rescan_remove();
	if (retry && !READ_ONCE(pcie->removing))
		queue_delayed_work(system_wq, &pcie->rescan_work, HZ);
}

/* Keep the firmware's AXI setup and permit the PCIe island to idle. */
static int apple_pcie_enable_axi_idle(void __iomem *axi)
{
	if (!axi)
		return 0;

	writel(readl(axi + AXI_IDLE_CTRL) | AXI_IDLE_ENABLE,
	       axi + AXI_IDLE_CTRL);
	if (!(readl(axi + AXI_IDLE_CTRL) & AXI_IDLE_ENABLE))
		return -EIO;

	return 0;
}

static int apple_pcie_suspend_noirq(struct device *dev)
{
	struct pci_host_bridge *bridge = dev_get_drvdata(dev);
	struct apple_pcie *pcie = pci_host_bridge_priv(bridge);
	struct apple_pcie_port *port;

	list_for_each_entry(port, &pcie->ports, entry)
		port->saved_intmsk = readl_relaxed(port->base + PORT_INTMSK);

	return 0;
}

static int apple_pcie_setup_refclk_atomic(struct apple_pcie *pcie,
					  struct apple_pcie_port *port)
{
	u32 stat;
	int res;

	if (pcie->hw->phy_lane_ctl)
		rmw_set(PHY_LANE_CTL_CFGACC, port->phy + pcie->hw->phy_lane_ctl);

	rmw_set(PHY_LANE_CFG_REFCLK0REQ, port->phy + PHY_LANE_CFG);
	res = readl_relaxed_poll_timeout_atomic(port->phy + PHY_LANE_CFG,
						stat,
						stat & PHY_LANE_CFG_REFCLK0ACK,
						10, 50000);
	if (res < 0)
		return res;

	rmw_set(PHY_LANE_CFG_REFCLK1REQ, port->phy + PHY_LANE_CFG);
	res = readl_relaxed_poll_timeout_atomic(port->phy + PHY_LANE_CFG,
						stat,
						stat & PHY_LANE_CFG_REFCLK1ACK,
						10, 50000);
	if (res < 0)
		return res;

	if (pcie->hw->phy_lane_ctl)
		rmw_clear(PHY_LANE_CTL_CFGACC, port->phy + pcie->hw->phy_lane_ctl);

	rmw_set(PHY_LANE_CFG_REFCLKEN, port->phy + PHY_LANE_CFG);

	if (pcie->hw->port_refclk)
		rmw_set(PORT_REFCLK_EN, port->base + pcie->hw->port_refclk);

	return 0;
}

static int apple_pcie_resume_noirq(struct device *dev)
{
	struct pci_host_bridge *bridge = dev_get_drvdata(dev);
	struct apple_pcie *pcie = pci_host_bridge_priv(bridge);
	struct apple_pcie_port *port;
	int idx, ret;

	ret = apple_pcie_enable_axi_idle(pcie->axi);
	if (ret)
		return ret;

	list_for_each_entry(port, &pcie->ports, entry) {
		bool need_link = !pcie->hw->tunneled &&
				 !(readl_relaxed(port->base + PORT_LINKSTS) &
				   PORT_LINKSTS_UP);

		if (!pcie->hw->tunneled) {
			rmw_set(PORT_APPCLK_EN, port->base + PORT_APPCLK);
			if (need_link) {
				u32 stat;

				if (pcie->hw->perst_handshake)
					rmw_set(PORT_T6050_PERST_PREP,
						port->base + pcie->hw->port_perst);
				rmw_clear(PORT_PERST_OFF,
					  port->base + pcie->hw->port_perst);
				if (port->reset)
					gpiod_set_value(port->reset, 1);
				ret = apple_pcie_setup_refclk_atomic(pcie, port);
				if (ret < 0)
					dev_warn(pcie->dev,
						 "%pOF refclk setup failed on resume (%d)\n",
						 port->np, ret);
				udelay(200);
				rmw_set(PORT_PERST_OFF,
					port->base + pcie->hw->port_perst);
				if (pcie->hw->perst_handshake) {
					if (readl_relaxed_poll_timeout_atomic(
						    port->base + PORT_T6050_RESET_STAT,
						    stat,
						    stat & PORT_T6050_RESET_STAT_READY,
						    100, 250000))
						dev_warn(pcie->dev,
							 "%pOF reset handshake timeout on resume (%#x)\n",
							 port->np, stat);
					rmw_clear(PORT_T6050_PERST_PREP,
						  port->base + pcie->hw->port_perst);
				}
				if (port->reset)
					gpiod_set_value(port->reset, 0);
				mdelay(20);
				if (readl_relaxed_poll_timeout_atomic(
					    port->base + PORT_STATUS, stat,
					    stat & PORT_STATUS_READY,
					    100, 250000))
					dev_warn(pcie->dev,
						 "%pOF ready wait timeout on resume (%#x)\n",
						 port->np, stat);
			}
			if (pcie->hw->port_refclk)
				rmw_clear(PORT_REFCLK_CGDIS,
					  port->base + pcie->hw->port_refclk);
			else
				rmw_set(PHY_LANE_CFG_REFCLKCGEN,
					port->phy + PHY_LANE_CFG);
			rmw_clear(PORT_APPCLK_CGDIS, port->base + PORT_APPCLK);
		}

		writel_relaxed(~0, port->base + PORT_INTSTAT);
		writel_relaxed(~0, port->base + PORT_LINKCMDSTS);
		apple_pcie_port_configure_msi(port);
		writel_relaxed(port->saved_intmsk, port->base + PORT_INTMSK);

		for (idx = 0; idx < port->sid_map_sz; idx++) {
			u32 val = test_bit(idx, port->sid_map) ? port->sid_vals[idx] : 0;

			apple_pcie_rid2sid_write(port, idx, val);
		}

		if (need_link) {
			u32 stat;

			writel_relaxed(PORT_LTSSMCTL_START, port->base + PORT_LTSSMCTL);
			if (readl_relaxed_poll_timeout_atomic(port->base + PORT_LINKSTS, stat,
							      stat & PORT_LINKSTS_UP,
							      100, 250000))
				dev_warn(pcie->dev, "%pOF link not up on resume (%#x)\n",
					 port->np, stat);
			else
				dev_info(pcie->dev, "%pOF link up on resume\n",
					 port->np);
		}
	}

	return 0;
}

static DEFINE_NOIRQ_DEV_PM_OPS(apple_pcie_pm_ops, apple_pcie_suspend_noirq,
			     apple_pcie_resume_noirq);

static int apple_pcie_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct pci_host_bridge *bridge;
	struct device_node *of_port;
	struct apple_pcie *pcie;
	const struct hw_info *hw = of_device_get_match_data(dev);
	struct resource *res;
	void __iomem *axi = NULL;
	int ret;

	if (!hw)
		return -ENODEV;

	/* Internal Apple PCIe controllers expose an AXI idle-control aperture. */
	if (!hw->tunneled) {
		res = platform_get_resource_byname(pdev, IORESOURCE_MEM, "axi");
		/* Preserve compatibility with older DTs without this resource. */
		if (res) {
			axi = devm_ioremap_resource(dev, res);
			if (IS_ERR(axi))
				return PTR_ERR(axi);
			ret = apple_pcie_enable_axi_idle(axi);
			if (ret)
				return dev_err_probe(dev, ret,
						     "AXI idle permission did not stick\n");
		}
	}

	/* A tunneled port uses the ACIO's reset, with no external PERST GPIO. */
	for_each_available_child_of_node(dev->of_node, of_port) {
		if (hw->tunneled)
			continue;
		ret = apple_pcie_probe_port(of_port);
		if (ret) {
			of_node_put(of_port);
			return dev_err_probe(dev, ret, "Port %pOF probe fail\n", of_port);
		}
	}

	bridge = devm_pci_alloc_host_bridge(dev, sizeof(*pcie));
	if (!bridge)
		return -ENOMEM;

	pcie = pci_host_bridge_priv(bridge);
	pcie->dev = dev;
	pcie->hw = hw;
	pcie->axi = axi;
	if (hw->tunneled) {
		ret = of_property_read_u32(dev->of_node, "apple,msi-vector-base",
					   &pcie->msi_vector_base);
		if (ret)
			return ret;
	}
	if (pcie->hw->reset_port)
		bridge->reset_root_port = apple_pcie_reset_root_port;
	pcie->base = devm_platform_ioremap_resource(pdev, 1);
	if (IS_ERR(pcie->base))
		return PTR_ERR(pcie->base);

	mutex_init(&pcie->lock);
	INIT_LIST_HEAD(&pcie->ports);
	INIT_DELAYED_WORK(&pcie->rescan_work, apple_pcie_rescan);

	ret = apple_msi_init(pcie);
	if (ret)
		return ret;

	ret = pci_host_common_init(pdev, bridge, &apple_pcie_cfg_ecam_ops);
	if (!ret) {
		WRITE_ONCE(pcie->registered, true);
		if (hw->tunneled)
			mod_delayed_work(system_wq, &pcie->rescan_work,
					 msecs_to_jiffies(100));
	}
	return ret;
}

static void apple_pcie_remove(struct platform_device *pdev)
{
	struct pci_host_bridge *bridge = platform_get_drvdata(pdev);
	struct apple_pcie *pcie = pci_host_bridge_priv(bridge);
	struct apple_pcie_port *port;

	WRITE_ONCE(pcie->removing, true);
	list_for_each_entry(port, &pcie->ports, entry) {
		writel(~0U, port->base + PORT_INTMSK);
		synchronize_irq(port->parent_irq);
	}
	cancel_delayed_work_sync(&pcie->rescan_work);
	pci_host_common_remove(pdev);
	list_for_each_entry(port, &pcie->ports, entry)
		of_node_put(port->np);
}

static const struct of_device_id apple_pcie_of_match[] = {
	{ .compatible = "apple,t6050-pcie",	.data = &t6050_hw },
	{ .compatible = "apple,t8142-pcie",	.data = &t8142_hw },
	{ .compatible = "apple,t8132-pcie-tunnel", .data = &t8132_tunnel_hw },
	{ .compatible = "apple,t6020-pcie",	.data = &t602x_hw },
	{ .compatible = "apple,pcie",		.data = &t8103_hw },
	{ }
};
MODULE_DEVICE_TABLE(of, apple_pcie_of_match);

static struct platform_driver apple_pcie_driver = {
	.probe	= apple_pcie_probe,
	.remove = apple_pcie_remove,
	.driver	= {
		.name			= "pcie-apple",
		.of_match_table		= apple_pcie_of_match,
		.suppress_bind_attrs	= true,
		.pm			= pm_sleep_ptr(&apple_pcie_pm_ops),
	},
};

/*
 * The tunneled root port has no Slot Capabilities, but its link comes up
 * only once the connection manager activates the PCIe tunnel, often after
 * the host's initial scan. Mark it a hotplug bridge so the scan reserves
 * hotplug windows for the switch the tunnel brings, as PCIe hotplug would;
 * this also keeps it out of D3, which would drop the tunnel. Its bus range is
 * widened when the link comes up.
 */
static void apple_pcie_tunnel_root_port_fixup(struct pci_dev *pdev)
{
	struct pci_host_bridge *bridge = pci_find_host_bridge(pdev->bus);
	struct device *host = bridge->dev.parent;

	if (pci_pcie_type(pdev) != PCI_EXP_TYPE_ROOT_PORT ||
	    !host || host->driver != &apple_pcie_driver.driver)
		return;

	if (!apple_pcie_lookup(host)->hw->tunneled)
		return;

	pci_info(pdev, "tunneled root port: reserving hotplug resources\n");
	pdev->is_hotplug_bridge = 1;
}
DECLARE_PCI_FIXUP_HEADER(PCI_VENDOR_ID_APPLE, PCI_ANY_ID,
			 apple_pcie_tunnel_root_port_fixup);

/*
 * Internal Apple PCIe root ports do not initialize L1 PM Substates / CLKREQ#
 * PHY sequencing in Linux and report PortCommonModeRestoreTime=0us and
 * PortTPowerOnTime=0us in L1SubCap (with ClockPM-). Enabling L1.1/L1.2 or
 * ClockPM on downstream links drops the link (observed on both BCM4388 and
 * GL9755). Keep ASPM L1 active while preventing L1SS/ClockPM transitions.
 */
static void apple_pcie_aspm_fixup(struct pci_dev *pdev)
{
	struct pci_host_bridge *bridge = pci_find_host_bridge(pdev->bus);
	struct device *host = bridge->dev.parent;

	if (!host || host->driver != &apple_pcie_driver.driver)
		return;
	if (apple_pcie_lookup(host)->hw->tunneled)
		return;
	if (pci_pcie_type(pdev) == PCI_EXP_TYPE_ROOT_PORT)
		return;

	pci_disable_link_state(pdev, PCIE_LINK_STATE_L1_1 |
				     PCIE_LINK_STATE_L1_2 |
				     PCIE_LINK_STATE_L1_1_PCIPM |
				     PCIE_LINK_STATE_L1_2_PCIPM |
				     PCIE_LINK_STATE_CLKPM);
}
DECLARE_PCI_FIXUP_FINAL(PCI_ANY_ID, PCI_ANY_ID, apple_pcie_aspm_fixup);
module_platform_driver(apple_pcie_driver);

MODULE_DESCRIPTION("Apple PCIe host bridge driver");
MODULE_LICENSE("GPL v2");
