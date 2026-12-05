// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc.
 *
 */

#include <linux/kernel.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/of.h>
#include <linux/suspend.h>

#include "mt7932.h"
#include "mcu.h"
#include "regs.h"
#include "../mt76_connac2_mac.h"
#include "../dma.h"

static const struct pci_device_id mt7932_pci_device_table[] = {
	{ PCI_DEVICE(PCI_VENDOR_ID_MEDIATEK, MT7932_CHIP_ID) },
	{},
};

/* Link power saving is not qualified yet: enabling it on J700 makes
 * authentication time out. Keep the parameter for controlled qualification.
 */
static bool mt7932_disable_aspm = true;
module_param_named(disable_aspm, mt7932_disable_aspm, bool, 0644);
MODULE_PARM_DESC(disable_aspm, "disable PCI ASPM support");

static bool mt7932_system_sleep = true;
module_param(mt7932_system_sleep, bool, 0444);
MODULE_PARM_DESC(mt7932_system_sleep, "Enable MT7932 host-mode system sleep");

static int mt7932e_init_reset(struct mt792x_dev *dev)
{
	int i, ret;

	mt76_wr(dev, dev->irq_map->host_irq_enable, 0);
	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, 0);
	set_bit(MT76_MCU_RESET, &dev->mphy.state);
	mt7932_cal_ack_abort(dev);
	wake_up(&dev->mt76.mcu.wait);
	tasklet_disable(&dev->mt76.irq_tasklet);
	mt76_wr(dev, dev->irq_map->host_irq_enable, 0);
	mt76_for_each_q_rx(&dev->mt76, i)
		napi_disable(&dev->mt76.napi[i]);
	napi_disable(&dev->mt76.tx_napi);
	ret = mt792x_wpdma_reset(dev, true);
	/* NAPI is joined and reset killed old firmware/DMA before this purge.
	 * mcu.mutex joins a cancelled waiter before its sequence can be reused.
	 */
	mutex_lock(&dev->mt76.mcu.mutex);
	skb_queue_purge(&dev->mt76.mcu.res_q);
	if (!ret)
		ret = mt7932_cal_ack_new_epoch(dev);
	mutex_unlock(&dev->mt76.mcu.mutex);
	mt76_for_each_q_rx(&dev->mt76, i)
		napi_enable(&dev->mt76.napi[i]);
	napi_enable(&dev->mt76.tx_napi);
	/* Removal also disables these instances. Balance them even on failure,
	 * but do not unmask IRQs, schedule NAPI or clear MCU_RESET on failure.
	 */
	if (ret) {
		mt76_set_irq_mask(&dev->mt76, dev->irq_map->host_irq_enable, ~0,
				  0);
		tasklet_enable(&dev->mt76.irq_tasklet);
		return ret;
	}
	tasklet_enable(&dev->mt76.irq_tasklet);
	clear_bit(MT76_MCU_RESET, &dev->mphy.state);
	local_bh_disable();
	mt76_for_each_q_rx(&dev->mt76, i)
		napi_schedule(&dev->mt76.napi[i]);
	napi_schedule(&dev->mt76.tx_napi);
	local_bh_enable();
	mt76_set_irq_mask(&dev->mt76, dev->irq_map->host_irq_enable, 0, 0);
	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, mt792x_pcie_mac_irq_mask(dev));
	return 0;
}

static void mt7932e_cleanup_device(struct mt792x_dev *dev)
{
	struct pci_dev *pdev = to_pci_dev(dev->mt76.dev);
	int i;
	struct mt76_connac_pm *pm = &dev->pm;
	struct ieee80211_hw *hw = mt76_hw(dev);

	if (dev->phy.chip_cap & MT792x_CHIP_CAP_WF_RF_PIN_CTRL_EVT_EN)
		wiphy_rfkill_stop_polling(hw->wiphy);

	cancel_work_sync(&dev->init_work);
	/* Stop accepting recovery requests before quiescing NAPI/DMA. */
	dev->hw_init_done = false;
	set_bit(MT76_MCU_RESET, &dev->mphy.state);
	mt7932_cal_ack_abort(dev);
	wake_up(&dev->mt76.mcu.wait);
	mt7932_host_quiesce(dev);
	cancel_work_sync(&dev->reset_work);
	mt76_unregister_device(&dev->mt76);
	mt76_for_each_q_rx(&dev->mt76, i)
		napi_disable(&dev->mt76.napi[i]);
	cancel_delayed_work_sync(&pm->ps_work);
	cancel_work_sync(&pm->wake_work);
	cancel_work_sync(&dev->reset_work);

	/* Prevent the IRQ handler from queuing more work during DMA cleanup. */
	set_bit(MT76_REMOVED, &dev->mphy.state);
	mt76_set_irq_mask(&dev->mt76, dev->irq_map->host_irq_enable, ~0, 0);
	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, 0);
	synchronize_irq(pdev->irq);
	mt792x_dma_disable(dev, true);

	mt76_connac2_tx_token_put(&dev->mt76);
	__mt792x_mcu_drv_pmctrl(dev);
	mt792x_dma_cleanup(dev);
	/* DMA cleanup joins TX NAPI, the final software tasklet producer.
	 * Disabling alone leaves a scheduled tasklet on the softirq list.
	 */
	mt76_set_irq_mask(&dev->mt76, dev->irq_map->host_irq_enable, ~0, 0);
	tasklet_kill(&dev->mt76.irq_tasklet);
	mt792x_wfsys_reset(dev);
	skb_queue_purge(&dev->mt76.mcu.res_q);
}

static u32 __mt7932_reg_addr(struct mt792x_dev *dev, u32 addr)
{
	static const struct mt76_connac_reg_map fixed_map[] = {
		{ 0x820d0000, 0x30000, 0x10000 }, /* WF_LMAC_TOP (WF_WTBLON) */
		{ 0x820ed000, 0x24800, 0x00800 }, /* WF_LMAC_TOP BN0 (WF_MIB) */
		{ 0x820e4000, 0x21000,
		  0x00400 }, /* WF_LMAC_TOP BN0 (WF_TMAC) */
		{ 0x820e7000, 0x21e00, 0x00200 }, /* WF_LMAC_TOP BN0 (WF_DMA) */
		{ 0x820eb000, 0x24200,
		  0x00400 }, /* WF_LMAC_TOP BN0 (WF_LPON) */
		{ 0x820e2000, 0x20800, 0x00400 }, /* WF_LMAC_TOP BN0 (WF_AGG) */
		{ 0x820e3000, 0x20c00, 0x00400 }, /* WF_LMAC_TOP BN0 (WF_ARB) */
		{ 0x820e5000, 0x21400,
		  0x00800 }, /* WF_LMAC_TOP BN0 (WF_RMAC) */
		{ 0x00400000, 0x80000, 0x10000 }, /* WF_MCU_SYSRAM */
		{ 0x00410000, 0x90000,
		  0x10000 }, /* WF_MCU_SYSRAM (configure register) */
		{ 0x40000000, 0x70000, 0x10000 }, /* WF_UMAC_SYSRAM */
		{ 0x54000000, 0x02000, 0x01000 }, /* WFDMA PCIE0 MCU DMA0 */
		{ 0x55000000, 0x03000, 0x01000 }, /* WFDMA PCIE0 MCU DMA1 */
		{ 0x58000000, 0x06000,
		  0x01000 }, /* WFDMA PCIE1 MCU DMA0 (MEM_DMA) */
		{ 0x59000000, 0x07000, 0x01000 }, /* WFDMA PCIE1 MCU DMA1 */
		{ 0x7c000000, 0xf0000, 0x10000 }, /* CONN_INFRA */
		{ 0x7c020000, 0xd0000, 0x10000 }, /* CONN_INFRA, WFDMA */
		{ 0x7c060000, 0xe0000,
		  0x10000 }, /* CONN_INFRA, conn_host_csr_top */
		{ 0x80020000, 0xb0000, 0x10000 }, /* WF_TOP_MISC_OFF */
		{ 0x81020000, 0xc0000, 0x10000 }, /* WF_TOP_MISC_ON */
		{ 0x820c0000, 0x08000, 0x04000 }, /* WF_UMAC_TOP (PLE) */
		{ 0x820c8000, 0x0c000, 0x02000 }, /* WF_UMAC_TOP (PSE) */
		{ 0x820cc000, 0x0e000, 0x01000 }, /* WF_UMAC_TOP (PP) */
		{ 0x820cd000, 0x0f000, 0x01000 }, /* WF_MDP_TOP */
		{ 0x74030000, 0x10000, 0x10000 }, /* PCIE_MAC_IREG */
		{ 0x820ce000, 0x21c00, 0x00200 }, /* WF_LMAC_TOP (WF_SEC) */
		{ 0x820cf000, 0x22000, 0x01000 }, /* WF_LMAC_TOP (WF_PF) */
		{ 0x820e0000, 0x20000, 0x00400 }, /* WF_LMAC_TOP BN0 (WF_CFG) */
		{ 0x820e1000, 0x20400, 0x00200 }, /* WF_LMAC_TOP BN0 (WF_TRB) */
		{ 0x820e9000, 0x23400,
		  0x00200 }, /* WF_LMAC_TOP BN0 (WF_WTBLOFF) */
		{ 0x820ea000, 0x24000,
		  0x00200 }, /* WF_LMAC_TOP BN0 (WF_ETBF) */
		{ 0x820ec000, 0x24600, 0x00200 }, /* WF_LMAC_TOP BN0 (WF_INT) */
		{ 0x820f0000, 0xa0000, 0x00400 }, /* WF_LMAC_TOP BN1 (WF_CFG) */
		{ 0x820f1000, 0xa0600, 0x00200 }, /* WF_LMAC_TOP BN1 (WF_TRB) */
		{ 0x820f2000, 0xa0800, 0x00400 }, /* WF_LMAC_TOP BN1 (WF_AGG) */
		{ 0x820f3000, 0xa0c00, 0x00400 }, /* WF_LMAC_TOP BN1 (WF_ARB) */
		{ 0x820f4000, 0xa1000,
		  0x00400 }, /* WF_LMAC_TOP BN1 (WF_TMAC) */
		{ 0x820f5000, 0xa1400,
		  0x00800 }, /* WF_LMAC_TOP BN1 (WF_RMAC) */
		{ 0x820f7000, 0xa1e00, 0x00200 }, /* WF_LMAC_TOP BN1 (WF_DMA) */
		{ 0x820f9000, 0xa3400,
		  0x00200 }, /* WF_LMAC_TOP BN1 (WF_WTBLOFF) */
		{ 0x820fa000, 0xa4000,
		  0x00200 }, /* WF_LMAC_TOP BN1 (WF_ETBF) */
		{ 0x820fb000, 0xa4200,
		  0x00400 }, /* WF_LMAC_TOP BN1 (WF_LPON) */
		{ 0x820fc000, 0xa4600, 0x00200 }, /* WF_LMAC_TOP BN1 (WF_INT) */
		{ 0x820fd000, 0xa4800, 0x00800 }, /* WF_LMAC_TOP BN1 (WF_MIB) */
	};
	int i;

	if (addr < SZ_1M)
		return addr;
	if (addr >= MT7932_WF_REMAP_PHYS &&
	    addr - MT7932_WF_REMAP_PHYS < MT7932_REMAP_WINDOW_SIZE)
		return MT7932_WF_REMAP_BAR + addr - MT7932_WF_REMAP_PHYS;
	if (addr >= MT7932_CONN_REMAP_PHYS &&
	    addr - MT7932_CONN_REMAP_PHYS < MT7932_REMAP_WINDOW_SIZE)
		return MT7932_CONN_REMAP_BAR + addr - MT7932_CONN_REMAP_PHYS;
	if (addr >= MT7932_CONN_REMAP_ALIAS &&
	    addr - MT7932_CONN_REMAP_ALIAS < MT7932_REMAP_WINDOW_SIZE)
		return MT7932_CONN_REMAP_BAR + addr - MT7932_CONN_REMAP_ALIAS;

	for (i = 0; i < ARRAY_SIZE(fixed_map); i++) {
		u32 ofs;

		if (addr < fixed_map[i].phys)
			continue;

		ofs = addr - fixed_map[i].phys;
		if (ofs > fixed_map[i].size)
			continue;

		return fixed_map[i].maps + ofs;
	}

	if ((addr >= 0x18000000 && addr < 0x18c00000) ||
	    (addr >= 0x70000000 && addr < 0x78000000) ||
	    (addr >= 0x7c000000 && addr < 0x7c400000))
		return mt7932_reg_map_l1(dev, addr);

	dev_err(dev->mt76.dev, "Access currently unsupported address %08x\n",
		addr);

	return 0;
}

static u32 mt7932_rr(struct mt76_dev *mdev, u32 offset)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	u32 addr = __mt7932_reg_addr(dev, offset);

	return dev->bus_ops->rr(mdev, addr);
}

static void mt7932_wr(struct mt76_dev *mdev, u32 offset, u32 val)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	u32 addr = __mt7932_reg_addr(dev, offset);

	dev->bus_ops->wr(mdev, addr, val);
}

static u32 mt7932_rmw(struct mt76_dev *mdev, u32 offset, u32 mask, u32 val)
{
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	u32 addr = __mt7932_reg_addr(dev, offset);

	return dev->bus_ops->rmw(mdev, addr, mask, val);
}

static int mt7932_pci_probe(struct pci_dev *pdev,
			    const struct pci_device_id *id)
{
	static const struct mt76_driver_ops drv_ops = {
		/* txwi_size = txd size + txp size */
		.txwi_size = MT_TXD_SIZE + sizeof(struct mt76_connac_hw_txp),
		.drv_flags = MT_DRV_TXWI_NO_FREE | MT_DRV_HW_MGMT_TXQ |
			     MT_DRV_AMSDU_OFFLOAD,
		.survey_flags = SURVEY_INFO_TIME_TX | SURVEY_INFO_TIME_RX |
				SURVEY_INFO_TIME_BSS_RX,
		.token_size = MT7932_TOKEN_SIZE,
		.tx_prepare_skb = mt7932e_tx_prepare_skb,
		.tx_complete_skb = mt76_connac_tx_complete_skb,
		.rx_check = mt7932_rx_check,
		.rx_skb = mt7932_queue_rx_skb,
		.rx_poll_complete = mt792x_rx_poll_complete,
		.sta_add = mt7932_mac_sta_add,
		.sta_event = mt7932_mac_sta_event,
		.sta_remove = mt7932_mac_sta_remove,
		.update_survey = mt792x_update_channel,
		.set_channel = mt7932_set_channel,
	};
	static const struct mt792x_hif_ops mt7932_pcie_ops = {
		.init_reset = mt7932e_init_reset,
		.reset = mt7932e_mac_reset,
		.mcu_init = mt7932e_mcu_init,
		.drv_own = mt792xe_mcu_drv_pmctrl,
		.fw_own = mt792xe_mcu_fw_pmctrl,
		.dma_prefetch = mt7932_dma_prefetch,
		.dma_config = mt7932_dma_config,
		.wfsys_reset = mt7932_wfsys_reset,
	};
	static const struct mt792x_pcie_reg mt7932_pcie_reg = {
		.imask = MT_PCIE_MAC_INT_ENABLE,
		.irq_mask = GENMASK(8, 0),
		.pm = MT_PCIE_MAC_PM,
	};
	static const struct mt792x_irq_map irq_map = {
		.host_irq_enable = MT_WFDMA0_HOST_INT_ENA,
		.tx = {
			.all_complete_mask = MT_INT_TX_DONE_ALL,
			.mcu_complete_mask = MT_INT_TX_DONE_MCU,
		},
		.rx = {
			.all_complete_mask = MT_INT_RX_DONE_ALL,
			.data_complete_mask = MT_INT_RX_DONE_DATA,
			.wm_complete_mask = MT_INT_RX_DONE_WM,
			.wm2_complete_mask = MT_INT_RX_DONE_WM2,
			.extra = {
				[MT_RXQ_MAIN_WA] = HOST_RX_DONE_INT_ENA3,
				[MT_RXQ_BAND1_WA] = MT7932_RX_DONE_INT_ENA8,
				[MT_RXQ_BAND1] = MT7932_RX_DONE_INT_ENA7,
				[MT_RXQ_BAND2] = MT7932_RX_DONE_INT_ENA5,
				[MT_RXQ_BAND2_WA] = MT7932_RX_DONE_INT_ENA6,
			},
		},
	};

	struct mt792x_irq_map *map;
	struct mt76_bus_ops *bus_ops;
	struct mt792x_dev *dev;
	struct mt76_dev *mdev;
	void __iomem *regs;
	u16 cmd;

	int ret;

	ret = pcim_enable_device(pdev);
	if (ret)
		return ret;

	pci_read_config_word(pdev, PCI_COMMAND, &cmd);
	if (!(cmd & PCI_COMMAND_MEMORY)) {
		cmd |= PCI_COMMAND_MEMORY;
		pci_write_config_word(pdev, PCI_COMMAND, cmd);
	}
	pci_set_master(pdev);

	ret = pci_alloc_irq_vectors(pdev, 1, 1, PCI_IRQ_ALL_TYPES);
	if (ret < 0)
		return ret;

	ret = dma_set_mask(&pdev->dev, DMA_BIT_MASK(32));
	if (ret)
		goto err_free_pci_vec;

	if (mt7932_disable_aspm)
		mt76_pci_disable_aspm(pdev);

	mdev = mt76_alloc_device(&pdev->dev, sizeof(struct mt7932_dev),
				 &mt7932_ops, &drv_ops);
	if (!mdev) {
		ret = -ENOMEM;
		goto err_free_pci_vec;
	}

	pci_set_drvdata(pdev, mdev);

	dev = container_of(mdev, struct mt792x_dev, mt76);

	regs = pcim_iomap_region(pdev, 0, pci_name(pdev));
	if (IS_ERR(regs)) {
		ret = PTR_ERR(regs);
		goto err_free_dev;
	}

	dev->fw_features = MT792x_FW_CAP_CNM;
	dev->hif_ops = &mt7932_pcie_ops;
	dev->pcie_reg = &mt7932_pcie_reg;
	dev->irq_map = &irq_map;
	mt76_mmio_init(&dev->mt76, regs);

	/* Describe all allocated RX sources so reset and resume restore
	 * the same mask as DMA initialization.
	 */
	map = devm_kmemdup(&pdev->dev, &irq_map, sizeof(irq_map), GFP_KERNEL);
	if (!map) {
		ret = -ENOMEM;
		goto err_free_dev;
	}

	map->rx.all_complete_mask |= MT7932_INT_RX_DONE_EXTRA;
	dev->irq_map = map;

	tasklet_init(&mdev->irq_tasklet, mt792x_irq_tasklet,
		     (unsigned long)dev);

	dev->phy.dev = dev;
	dev->phy.mt76 = &dev->mt76.phy;
	dev->mt76.phy.priv = &dev->phy;
	dev->bus_ops = dev->mt76.bus;
	bus_ops = devm_kmemdup(dev->mt76.dev, dev->bus_ops, sizeof(*bus_ops),
			       GFP_KERNEL);
	if (!bus_ops) {
		ret = -ENOMEM;
		goto err_free_dev;
	}

	bus_ops->rr = mt7932_rr;
	bus_ops->wr = mt7932_wr;
	bus_ops->rmw = mt7932_rmw;
	dev->mt76.bus = bus_ops;

	if (!mt7932_disable_aspm && mt76_pci_aspm_supported(pdev))
		dev->aspm_supported = true;

	/* Teardown/recovery leaves the MT7932 in ROM. A warm probe needs
	 * WFSYS reset followed by driver ownership, without handing ownership
	 * to firmware first. The reset below performs that sequence.
	 */

	mdev->rev = (MT7932_CHIP_ID << 16) |
		    FIELD_GET(MT7932_HW_REV_MASK, mt76_rr(dev, MT7932_HW_REV));
	mt76_wr(dev, MT7932_PCIE_REMAP(1),
		FIELD_PREP(MT7932_PCIE_REMAP_TARGET,
			   MT7932_WF_REMAP_PHYS >> 16) |
			MT7932_PCIE_REMAP_WF_CONTROL);
	udelay(MT7932_PCIE_REMAP_SETTLE_US);
	mt76_wr(dev, MT7932_PCIE_REMAP(2),
		FIELD_PREP(MT7932_PCIE_REMAP_TARGET,
			   MT7932_CONN_REMAP_PHYS >> 16) |
			MT7932_PCIE_REMAP_CONN_CONTROL);
	udelay(MT7932_PCIE_REMAP_SETTLE_US);
	if (FIELD_GET(MT7932_PCIE_REMAP_TARGET,
		      mt76_rr(dev, MT7932_PCIE_REMAP(1))) !=
		    MT7932_WF_REMAP_PHYS >> 16 ||
	    FIELD_GET(MT7932_PCIE_REMAP_TARGET,
		      mt76_rr(dev, MT7932_PCIE_REMAP(2))) !=
		    MT7932_CONN_REMAP_PHYS >> 16) {
		ret = -EIO;
		goto err_free_dev;
	}
	dev_info(mdev->dev, "ASIC revision: %04x\n", mdev->rev);
	ret = mt7932_host_init(dev);
	if (ret)
		goto err_free_dev;

	ret = mt792x_wfsys_reset(dev);
	if (ret)
		goto err_free_dev;
	ret = mt7932_cal_ack_init(dev);
	if (ret)
		goto err_free_dev;

	mt76_wr(dev, irq_map.host_irq_enable, 0);

	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, mt792x_pcie_mac_irq_mask(dev));

	ret = devm_request_irq(mdev->dev, pdev->irq, mt792x_irq_handler,
			       IRQF_SHARED, KBUILD_MODNAME, dev);
	if (ret)
		goto err_free_dev;

	ret = mt7932_dma_init(dev);
	if (ret)
		goto err_free_irq;

	ret = mt7932_register_device(dev);
	if (ret)
		goto err_cleanup;

	/* Finish shared-radio bootstrap before the Bluetooth function probes. */
	flush_work(&dev->init_work);
	if (!dev->hw_init_done) {
		ret = -EIO;
		goto err_cleanup;
	}

	if (of_property_read_bool(dev->mt76.dev->of_node, "wakeup-source"))
		device_init_wakeup(dev->mt76.dev, true);

	return 0;

err_cleanup:
	/* Unwind DMA/NAPI and initialized work even if registration failed.
	 * mt76_unregister_device() skips hardware that was never registered.
	 */
	mt7932e_cleanup_device(dev);
err_free_irq:
	devm_free_irq(&pdev->dev, pdev->irq, dev);
err_free_dev:
	mt7932_host_quiesce(dev);
	mt76_free_device(&dev->mt76);
err_free_pci_vec:
	pci_free_irq_vectors(pdev);

	return ret;
}

static void mt7932_pci_remove(struct pci_dev *pdev)
{
	struct mt76_dev *mdev = pci_get_drvdata(pdev);
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);

	if (of_property_read_bool(dev->mt76.dev->of_node, "wakeup-source"))
		device_init_wakeup(dev->mt76.dev, false);

	mt7932e_cleanup_device(dev);
	set_bit(MT76_REMOVED, &mdev->phy.state);
	devm_free_irq(&pdev->dev, pdev->irq, dev);
	mt76_free_device(&dev->mt76);
	pci_free_irq_vectors(pdev);
}

static int mt7932_pci_prepare(struct device *device)
{
	/* mac80211 removes interfaces and stops the radio before PCI suspend. */
	if (!mt7932_system_sleep)
		return -EOPNOTSUPP;

	return 0;
}

static void mt7932_pci_enable_polling(struct mt76_dev *mdev, bool schedule)
{
	int i;

	mt76_worker_enable(&mdev->tx_worker);
	mt76_for_each_q_rx(mdev, i) {
		napi_enable(&mdev->napi[i]);
	}
	napi_enable(&mdev->tx_napi);
	if (!schedule)
		return;

	local_bh_disable();
	mt76_for_each_q_rx(mdev, i) {
		napi_schedule(&mdev->napi[i]);
	}
	napi_schedule(&mdev->tx_napi);
	local_bh_enable();
}

static void mt7932_pci_enable_io(struct mt792x_dev *dev)
{
	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, mt792x_pcie_mac_irq_mask(dev));
	mt76_connac_irq_enable(&dev->mt76,
			       dev->irq_map->tx.all_complete_mask |
				       dev->irq_map->rx.all_complete_mask |
				       MT_INT_MCU_CMD);
	mt76_set(dev, MT_MCU2HOST_SW_INT_ENA, MT_MCU_CMD_WAKE_RX_PCIE);
	mt76_set(dev, MT_WFDMA0_GLO_CFG,
		 MT_WFDMA0_GLO_CFG_TX_DMA_EN | MT_WFDMA0_GLO_CFG_RX_DMA_EN);
	mt7932_pci_enable_polling(&dev->mt76, true);
}

static int mt7932_pci_suspend(struct device *device)
{
	struct pci_dev *pdev = to_pci_dev(device);
	struct mt76_dev *mdev = pci_get_drvdata(pdev);
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct mt76_connac_pm *pm = &dev->pm;
	bool dma_idle;
	int i, err;

	if (!mt7932_system_sleep)
		return -EOPNOTSUPP;
	if (!dev->hw_init_done ||
	    test_bit(MT76_STATE_RUNNING, &dev->mphy.state) ||
	    READ_ONCE(mdev->vif_mask))
		return -EBUSY;

	pm->suspended = true;
	flush_work(&dev->reset_work);
	cancel_delayed_work_sync(&pm->ps_work);
	cancel_work_sync(&pm->wake_work);
	cancel_delayed_work_sync(&dev->mphy.mac_work);

	mt7932_roc_abort_sync(dev);

	err = mt792x_mcu_drv_pmctrl(dev);
	if (err < 0)
		goto restore_suspend;

	if (!wait_event_timeout(dev->wait, !dev->regd_in_progress, 5 * HZ)) {
		err = -EBUSY;
		goto restore_suspend;
	}
	if (dev->fw_assert) {
		err = -EIO;
		goto restore_suspend;
	}
	if (!wait_event_timeout(mdev->tx_wait,
				!mt76_has_tx_pending(&dev->mphy) &&
					!READ_ONCE(mdev->token_count),
				HZ / 2)) {
		err = -EBUSY;
		goto restore_suspend;
	}
	err = mt7932_mcu_hif_ctrl(dev, MT7932_HIF_SUSPEND);
	if (err)
		goto restore_native_hif;

	napi_disable(&mdev->tx_napi);
	mt76_worker_disable(&mdev->tx_worker);

	mt76_for_each_q_rx(mdev, i) {
		napi_disable(&mdev->napi[i]);
	}

	/* wait until dma is idle  */
	dma_idle = mt76_poll(dev, MT_WFDMA0_GLO_CFG,
			     MT_WFDMA0_GLO_CFG_TX_DMA_BUSY |
				     MT_WFDMA0_GLO_CFG_RX_DMA_BUSY,
			     0, 1000);
	if (!dma_idle) {
		mt7932_pci_enable_polling(mdev, true);
		err = -ETIMEDOUT;
		goto restore_native_hif;
	}

	/* put dma disabled */
	mt76_clear(dev, MT_WFDMA0_GLO_CFG,
		   MT_WFDMA0_GLO_CFG_TX_DMA_EN | MT_WFDMA0_GLO_CFG_RX_DMA_EN);

	/* disable interrupt */
	mt76_wr(dev, dev->irq_map->host_irq_enable, 0);
	mt76_wr(dev, MT_PCIE_MAC_INT_ENABLE, 0x0);
	synchronize_irq(pdev->irq);
	tasklet_kill(&mdev->irq_tasklet);

	err = mt792x_mcu_fw_pmctrl(dev);
	if (!err && !test_bit(MT76_STATE_PM, &dev->mphy.state))
		err = -EBUSY;
	if (err) {
		if (__mt792xe_mcu_drv_pmctrl(dev)) {
			mt7932_pci_enable_polling(mdev, false);
			goto restore_suspend;
		}
		mt7932_pci_enable_io(dev);
		goto restore_native_hif;
	}

	/*
	 * Keep the parent PCIe root complex domain powered across s2idle so
	 * the link and shared MT7932/MT793B radio stay alive even when the
	 * Bluetooth function is unbound.
	 */
	if (pm_suspend_target_state == PM_SUSPEND_TO_IDLE)
		device_set_wakeup_path(device);

	return 0;

restore_native_hif:
	/* A failed wait can still mean firmware received the suspend. */
	if (mt7932_mcu_hif_ctrl(dev, MT7932_HIF_RESUME))
		dev_warn(mdev->dev,
			 "failed to restore MT7932 HIF after suspend error\n");
restore_suspend:
	pm->suspended = false;

	if (err < 0)
		mt792x_reset(&dev->mt76);

	return err;
}

static int mt7932_pci_resume(struct device *device)
{
	struct pci_dev *pdev = to_pci_dev(device);
	struct mt76_dev *mdev = pci_get_drvdata(pdev);
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	struct mt76_connac_pm *pm = &dev->pm;

	int err;

	err = mt792x_mcu_drv_pmctrl(dev);
	if (err < 0)
		goto failed_io;

	err = mt792x_wpdma_reinit_cond(dev);
	if (err < 0)
		goto failed_io;

	mt7932_pci_enable_io(dev);
	err = mt7932_mcu_hif_ctrl(dev, MT7932_HIF_RESUME);

	/* mac80211 restarts the interface and reapplies domain and SAR. */
	goto out;

failed_io:
	mt7932_pci_enable_polling(mdev, false);
out:
	pm->suspended = false;

	if (err < 0)
		mt792x_reset(&dev->mt76);

	return err;
}

static u32 mt7932_aer_rr(struct mt76_dev *mdev, u32 offset)
{
	return 0;
}

/* Deliberate no-op: writes must not reach MMIO after a fatal PCI error. */
static void mt7932_aer_wr(struct mt76_dev *mdev, u32 offset, u32 val)
{
}

static u32 mt7932_aer_rmw(struct mt76_dev *mdev, u32 offset, u32 mask, u32 val)
{
	return 0;
}

/* Fence subsequent MMIO after an unrecoverable PCI error. Cleanup callers
 * still use the bus accessors: reads/RMW return zero and writes are discarded.
 */
static const struct mt76_bus_ops mt7932_aer_bus_hung_ops = {
	.rr = mt7932_aer_rr,
	.wr = mt7932_aer_wr,
	.rmw = mt7932_aer_rmw,
	.type = MT76_BUS_MMIO,
};

static void mt7932_pci_set_aer_bus_hung_ops(struct mt792x_dev *dev)
{
	if (READ_ONCE(dev->mt76.bus) == &mt7932_aer_bus_hung_ops)
		return;

	atomic_set(&dev->mt76.bus_hung, true);
	WRITE_ONCE(dev->mt76.bus, &mt7932_aer_bus_hung_ops);
}

static pci_ers_result_t mt7932_error_detected(struct pci_dev *pdev,
					      pci_channel_state_t state)
{
	struct mt76_dev *mdev = pci_get_drvdata(pdev);
	struct mt792x_dev *dev = container_of(mdev, struct mt792x_dev, mt76);
	u32 aer_unc_val = 0, aer_co_val = 0;

	dev_err(mdev->dev, "PCIE error detect state: %d\n", state);

	/* Clear SW IRQ tasklet first */
	tasklet_kill(&mdev->irq_tasklet);

	if (state == pci_channel_io_perm_failure) {
		mt7932_pci_set_aer_bus_hung_ops(dev);
		return PCI_ERS_RESULT_DISCONNECT;
	}

	pci_read_config_dword(pdev, PCIE_AER_UNC_STATUS_OFFSET, &aer_unc_val);
	pci_read_config_dword(pdev, PCIE_AER_CO_STATUS_OFFSET, &aer_co_val);

	dev_warn(mdev->dev, "PCIE_AER_UNC_STATUS_OFFSET: 0x%x\n", aer_unc_val);
	dev_warn(mdev->dev, "PCIE_AER_CO_STATUS_OFFSET: 0x%x\n", aer_co_val);

	/**
	 * Due to this error is from link error and this AER is un-correctable,
	 * so can't covered by device
	 **/
	if (aer_unc_val != 0) {
		mt7932_pci_set_aer_bus_hung_ops(dev);
		return PCI_ERS_RESULT_DISCONNECT;
	}

	/**
	 * Try to recover it when state is pci_channel_io_frozen or
	 * AER is correctable error
	 **/
	if (state == pci_channel_io_frozen || aer_co_val != 0) {
		/* Disable PCIE activity first. */
		pci_disable_device(pdev);
		return PCI_ERS_RESULT_NEED_RESET;
	}

	return PCI_ERS_RESULT_NONE;
}

static pci_ers_result_t mt7932_slot_reset(struct pci_dev *pdev)
{
	struct mt76_dev *mdev = pci_get_drvdata(pdev);
	int ret = 0;

	ret = pci_enable_device_mem(pdev);

	if (ret) {
		dev_err(mdev->dev, "pci_enable_device_mem failed: %d\n", ret);
		return PCI_ERS_RESULT_DISCONNECT;
	}

	pci_set_master(pdev);
	pci_restore_state(pdev);
	pci_save_state(pdev);
	/* Also try do the vendor reset to let it more clear. */
	mt792x_reset(mdev);

	return PCI_ERS_RESULT_RECOVERED;
}

static const struct pci_error_handlers mt7932_err_handler = {
	.error_detected = mt7932_error_detected,
	.slot_reset = mt7932_slot_reset,
};

static void mt7932_pci_shutdown(struct pci_dev *pdev)
{
	mt7932_pci_remove(pdev);
}

static const struct dev_pm_ops mt7932_pm_ops = {
	.prepare = pm_sleep_ptr(mt7932_pci_prepare),
	SYSTEM_SLEEP_PM_OPS(mt7932_pci_suspend, mt7932_pci_resume)
};

static struct pci_driver mt7932_pci_driver = {
	.name = KBUILD_MODNAME,
	.id_table = mt7932_pci_device_table,
	.probe = mt7932_pci_probe,
	.remove = mt7932_pci_remove,
	.shutdown = mt7932_pci_shutdown,
	.driver.pm = pm_sleep_ptr(&mt7932_pm_ops),
	.err_handler = &mt7932_err_handler,
};

module_pci_driver(mt7932_pci_driver);

MODULE_DEVICE_TABLE(pci, mt7932_pci_device_table);
MODULE_DESCRIPTION("MediaTek MT7932 (PCIe) wireless driver");
MODULE_AUTHOR("Cody Ho <codyho@stanford.edu>");
MODULE_LICENSE("Dual BSD/GPL");
