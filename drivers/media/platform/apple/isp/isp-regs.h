// SPDX-License-Identifier: GPL-2.0-only
/* Copyright 2023 Eileen Yoon <eyn@gmx.com> */

#ifndef __ISP_REGS_H__
#define __ISP_REGS_H__

#include "isp-drv.h"

#define ISP_COPROC_FABRIC_0    0x738
#define ISP_COPROC_FABRIC_1    0x798
#define ISP_COPROC_FABRIC_2    0x7f8
#define ISP_COPROC_FABRIC_3    0x858

#define ISP_COPROC_RVBAR       0x1050000
#define ISP_COPROC_EDPRCR      0x1010310
#define ISP_COPROC_CONTROL     0x1400044
#define ISP_COPROC_STATUS      0x1400048
#define ISP_COPROC_HALT_H16    0x1600040
#define ISP_COPROC_CONTROL_H16 0x1600044
#define ISP_COPROC_STATUS_H16  0x1600048

#define ISP_COPROC_IRQ_MASK_0  0x1400a00
#define ISP_COPROC_IRQ_MASK_1  0x1400a04
#define ISP_COPROC_IRQ_MASK_2  0x1400a08
#define ISP_COPROC_IRQ_MASK_3  0x1400a0c
#define ISP_COPROC_IRQ_MASK_4  0x1400a10
#define ISP_COPROC_IRQ_MASK_5  0x1400a14

#define ISP_MBOX_IRQ_INTERRUPT       0x00
#define ISP_MBOX_IRQ_ENABLE          0x04
#define ISP_MBOX_IRQ_ENABLE_T6031    0x08
#define ISP_MBOX2_IRQ_DOORBELL       0x00
#define ISP_MBOX2_IRQ_ACK            0x0c
#define ISP_MBOX2_IRQ_DOORBELL_H16   0x0c
#define ISP_MBOX2_IRQ_ACK_H16        0x18

#define ISP_GPIO_0	       0x00
#define ISP_GPIO_1	       0x04
#define ISP_GPIO_2	       0x08
#define ISP_GPIO_3	       0x0c
#define ISP_GPIO_4	       0x10
#define ISP_GPIO_5	       0x14
#define ISP_GPIO_6	       0x18
#define ISP_GPIO_7	       0x1c
#define ISP_GPIO_CLOCK_EN      0x20

static inline u32 isp_mbox_read32(struct apple_isp *isp, u32 reg)
{
	return readl(isp->mbox + reg);
}

static inline void isp_mbox_write32(struct apple_isp *isp, u32 reg, u32 val)
{
	writel(val, isp->mbox + reg);
}

static inline u32 isp_coproc_ctrl_reg(const struct apple_isp *isp)
{
	return isp->hw->coproc_ctrl ?: ISP_COPROC_CONTROL;
}

static inline u32 isp_coproc_status_reg(const struct apple_isp *isp)
{
	return isp->hw->coproc_status ?: ISP_COPROC_STATUS;
}

static inline u32 isp_mbox2_doorbell_reg(const struct apple_isp *isp)
{
	return isp->hw->mbox2_doorbell ?: ISP_MBOX2_IRQ_DOORBELL;
}

static inline u32 isp_mbox2_ack_reg(const struct apple_isp *isp)
{
	return isp->hw->mbox2_ack ?: ISP_MBOX2_IRQ_ACK;
}

static inline void isp_mbox2_write32(struct apple_isp *isp, u32 reg, u32 val)
{
	writel(val, isp->mbox2 + reg);
}

#endif /* __ISP_REGS_H__ */
