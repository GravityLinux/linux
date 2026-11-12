// SPDX-License-Identifier: BSD-3-Clause-Clear
/* Copyright (c) 2026 The Gravity Linux Contributors */
/* Copyright (C) 2020 MediaTek Inc. */
#include "mt7932.h"
#include "regs.h"
#include "../dma.h"

#define PREFETCH(_base, _depth) (((_base) << 16) | (_depth))

void mt7932_dma_prefetch(struct mt792x_dev *dev)
{
	static const u8 rx_rings[] = { 0, 2, 3, 4, 5, 6, 7, 8 };
	u32 base = 0;
	int i;

	mt76_clear(dev, MT_WFDMA0_GLO_CFG,
		   MT_WFDMA0_GLO_CFG_CSR_DISP_BASE_PTR_CHAIN_EN);
	for (i = 0; i < ARRAY_SIZE(rx_rings); i++) {
		u32 depth = rx_rings[i] == 2 ? 8 : 4;

		mt76_wr(dev, MT_WFDMA0_RX_RING0_EXT_CTRL + 4 * rx_rings[i],
			PREFETCH(base, depth));
		base += depth * 16;
	}
	for (i = 0; i <= 18; i++) {
		u32 depth = i == 4 || i == 8 || i == 12 ? 12 : 4;

		if (i == 15)
			continue;
		mt76_wr(dev, MT_WFDMA0_TX_RING0_EXT_CTRL + 4 * i,
			PREFETCH(base, depth));
		base += depth * 16;
	}
}

void mt7932_dma_config(struct mt792x_dev *dev)
{
	mt76_wr(dev, MT_WFDMA0_GLO_CFG,
		MT_WFDMA0_GLO_CFG_TX_WB_DDONE |
			MT_WFDMA0_GLO_CFG_FIFO_LITTLE_ENDIAN |
			MT_WFDMA0_GLO_CFG_CSR_DISP_BASE_PTR_CHAIN_EN |
			MT_WFDMA0_GLO_CFG_OMIT_RX_INFO_PFET2 |
			MT_WFDMA0_GLO_CFG_OMIT_TX_INFO |
			MT_WFDMA0_GLO_CFG_CLK_GAT_DIS);
	mt76_wr(dev, MT_WFDMA0_INT_RX_PRI, GENMASK(3, 2));
	mt76_wr(dev, MT7932_DMA_BOOT_CONTROL, MT7932_DMA_BOOT_CONTROL_INIT);
}

int mt7932_wfsys_reset(struct mt792x_dev *dev)
{
	mt76_wr(dev, MT7932_PCIE_REMAP(0), MT7932_PCIE_REMAP_RESET);
	udelay(2);
	mt76_wr(dev, MT7932_WFSYS_RESET_PREPARE, 0);
	usleep_range(1000, 1500);
	mt76_wr(dev, MT7932_WFSYS_RESET_CONTROL, 1);
	msleep(50);
	mt76_wr(dev, MT7932_WFSYS_RESET_CONTROL, 0);
	mt76_wr(dev, MT7932_PCIE_REMAP(0), MT7932_PCIE_REMAP_RUNTIME);
	if (!mt76_poll_msec(dev, MT7932_WFSYS_STATUS, MT7932_WFSYS_STATUS_READY,
			    MT7932_WFSYS_STATUS_READY, 300))
		return -ETIMEDOUT;
	return __mt792xe_mcu_drv_pmctrl(dev);
}

int mt7932_dma_init(struct mt792x_dev *dev)
{
	int i, ret;

	mt76_dma_attach(&dev->mt76);

	ret = mt792x_dma_disable(dev, true);
	if (ret)
		return ret;

	/* init tx queue */
	ret = mt76_connac_init_tx_queues(dev->phy.mt76, MT7932_TXQ_BAND0,
					 MT7932_TX_RING_SIZE, MT_TX_RING_BASE,
					 NULL, 0);
	if (ret)
		goto free_page_pools;

	mt76_wr(dev, MT_WFDMA0_TX_RING0_EXT_CTRL, 0x4);

	/* command to WM */
	ret = mt76_init_mcu_queue(&dev->mt76, MT_MCUQ_WM, MT7932_TXQ_MCU_WM,
				  MT7932_TX_MCU_RING_SIZE, MT_TX_RING_BASE);
	if (ret)
		goto free_page_pools;

	/* firmware download */
	ret = mt76_init_mcu_queue(&dev->mt76, MT_MCUQ_FWDL, MT7932_TXQ_FWDL,
				  MT7932_TX_FWDL_RING_SIZE, MT_TX_RING_BASE);
	if (ret)
		goto free_page_pools;

	/* event from WM before firmware download */
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_MCU],
			       MT7932_RXQ_MCU_WM, 32, 2352,
			       MT_RX_EVENT_RING_BASE);
	if (ret)
		goto free_page_pools;

	/* Change mcu queue after firmware download */
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_MCU_WA],
			       MT7932_RXQ_MCU_WM, 32, 2352, MT_WFDMA0(0x540));
	if (ret)
		goto free_page_pools;

	/* rx data */
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_MAIN_WA], 3, 32,
			       2352, MT_RX_EVENT_RING_BASE);
	if (ret)
		goto free_page_pools;
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_BAND1_WA], 8, 64,
			       2352, MT_RX_EVENT_RING_BASE);
	if (ret)
		goto free_page_pools;
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_BAND1], 7, 512, 2352,
			       MT_RX_EVENT_RING_BASE);
	if (ret)
		goto free_page_pools;
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_BAND2], 5, 224, 2352,
			       MT_RX_EVENT_RING_BASE);
	if (ret)
		goto free_page_pools;
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_BAND2_WA], 6, 128,
			       2352, MT_RX_EVENT_RING_BASE);
	if (ret)
		goto free_page_pools;
	ret = mt76_queue_alloc(dev, &dev->mt76.q_rx[MT_RXQ_MAIN],
			       MT7932_RXQ_BAND0, 512, 2352,
			       MT_RX_DATA_RING_BASE);
	if (ret)
		goto free_page_pools;

	ret = mt76_init_queues(dev, mt792x_poll_rx);
	if (ret < 0)
		goto free_page_pools;

	netif_napi_add_tx(dev->mt76.tx_napi_dev, &dev->mt76.tx_napi,
			  mt792x_poll_tx);
	napi_enable(&dev->mt76.tx_napi);

	return mt792x_dma_enable(dev);

free_page_pools:
	/* Queue descriptors and entries are device-managed. Page pools are
	 * not, and no NAPI instances exist on these allocation failure paths.
	 */
	mt76_for_each_q_rx(&dev->mt76, i) {
		page_pool_destroy(dev->mt76.q_rx[i].page_pool);
		dev->mt76.q_rx[i].page_pool = NULL;
	}
	return ret;
}
