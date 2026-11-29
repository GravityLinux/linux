// SPDX-License-Identifier: GPL-2.0-only
/*
 * Apple UAT (Unified Address Translator) 16 KiB 3-level page table allocator.
 *
 * Copyright (c) The Gravity Linux Contributors
 *
 * Based on io-pgtable-dart and io-pgtable-arm.
 */

#define pr_fmt(fmt)	"apple-uat io-pgtable: " fmt

#include <linux/atomic.h>
#include <linux/bitops.h>
#include <linux/bits.h>
#include <linux/io-pgtable.h>
#include <linux/kernel.h>
#include <linux/sizes.h>
#include <linux/slab.h>
#include <linux/types.h>

#include <asm/barrier.h>
#include "iommu-pages.h"

/*
 * Apple UAT geometry (42-bit VA/PA, 16 KiB granule, 3 levels):
 *  - Level 0 (root): 64 entries (bits 41:36, 64 GiB each)
 *  - Level 1:        2048 entries (bits 35:25, 32 MiB each)
 *  - Level 2 (leaf): 2048 entries (bits 24:14, 16 KiB pages)
 */
#define APPLE_UAT_PAGE_SHIFT		14
#define APPLE_UAT_PAGE_SIZE		SZ_16K
#define APPLE_UAT_L0_ENTRIES		64
#define APPLE_UAT_PTES_PER_TABLE	(APPLE_UAT_PAGE_SIZE / sizeof(u64))

#define APPLE_UAT_L0_SHIFT		36
#define APPLE_UAT_L1_SHIFT		25
#define APPLE_UAT_L2_SHIFT		14

#define APPLE_UAT_L0_MASK		(APPLE_UAT_L0_ENTRIES - 1)
#define APPLE_UAT_L1_MASK		(APPLE_UAT_PTES_PER_TABLE - 1)
#define APPLE_UAT_L2_MASK		(APPLE_UAT_PTES_PER_TABLE - 1)

#define APPLE_UAT_PTE_ADDR_MASK		GENMASK_ULL(41, 14)

#define APPLE_UAT_PTE_VALID		BIT_ULL(0)
#define APPLE_UAT_PTE_TYPE_TABLE	(BIT_ULL(1) | BIT_ULL(0))
#define APPLE_UAT_PTE_TYPE_PAGE		(BIT_ULL(1) | BIT_ULL(0))

#define APPLE_UAT_PTE_ATTR_NORMAL	(0ULL << 2)
#define APPLE_UAT_PTE_ATTR_DEVICE	(1ULL << 2)
#define APPLE_UAT_PTE_ATTR_SHARED	(2ULL << 2)

#define APPLE_UAT_PTE_AP_FW		(1ULL << 6)
#define APPLE_UAT_PTE_AP_USER		(2ULL << 6)
#define APPLE_UAT_PTE_AP_RO		(3ULL << 6)

#define APPLE_UAT_PTE_AF		BIT_ULL(10)
#define APPLE_UAT_PTE_NG		BIT_ULL(11)
#define APPLE_UAT_PTE_UXN		BIT_ULL(54)
#define APPLE_UAT_PTE_OS		BIT_ULL(55)

typedef u64 uat_iopte;

struct apple_uat_io_pgtable {
	struct io_pgtable	iop;
	uat_iopte		*pgd;
};

#define io_pgtable_to_data(x)						\
	container_of((x), struct apple_uat_io_pgtable, iop)

#define io_pgtable_ops_to_data(x)					\
	io_pgtable_to_data(io_pgtable_ops_to_pgtable(x))

static inline uat_iopte *uat_iopte_deref(uat_iopte pte)
{
	return phys_to_virt(pte & APPLE_UAT_PTE_ADDR_MASK);
}

static inline unsigned int uat_l0_index(unsigned long iova)
{
	return (iova >> APPLE_UAT_L0_SHIFT) & APPLE_UAT_L0_MASK;
}

static inline unsigned int uat_l1_index(unsigned long iova)
{
	return (iova >> APPLE_UAT_L1_SHIFT) & APPLE_UAT_L1_MASK;
}

static inline unsigned int uat_l2_index(unsigned long iova)
{
	return (iova >> APPLE_UAT_L2_SHIFT) & APPLE_UAT_L2_MASK;
}

static uat_iopte uat_prot_to_pte(int prot)
{
	uat_iopte pte = APPLE_UAT_PTE_OS | APPLE_UAT_PTE_AF |
			APPLE_UAT_PTE_TYPE_PAGE;

	/* All io-pgtable-apple-uat tables belong to ASID-tagged user VMs: always set nG. */
	pte |= APPLE_UAT_PTE_NG;
	if (prot & IOMMU_PRIV) {
		pte |= APPLE_UAT_PTE_AP_FW;
	} else if (!(prot & IOMMU_WRITE) && (prot & IOMMU_NOEXEC)) {
		/* Read-only, non-executable user GPU mapping (`AP = 3`, `UXN = 1`). */
		pte |= APPLE_UAT_PTE_AP_RO;
	} else {
		pte |= APPLE_UAT_PTE_AP_USER;
	}

	if (prot & IOMMU_MMIO)
		pte |= APPLE_UAT_PTE_ATTR_DEVICE;
	else if (prot & IOMMU_CACHE)
		pte |= APPLE_UAT_PTE_ATTR_SHARED;
	else
		pte |= APPLE_UAT_PTE_ATTR_NORMAL;

	/*
	 * On Apple UAT leaf descriptors, bit 54 (UXN) is set on writable or
	 * explicitly non-executable mappings and clear on RO / shader-executable
	 * pages (`PTE_GPU_SHARED_RO_EXEC`).
	 */
	if (prot & (IOMMU_WRITE | IOMMU_NOEXEC))
		pte |= APPLE_UAT_PTE_UXN;

	return pte;
}

static inline void uat_sync_pte_range(const void *ptr, size_t len)
{
#ifdef CONFIG_ARM64
	unsigned long addr = (unsigned long)ptr & ~63UL;
	unsigned long end = (unsigned long)ptr + len;

	for (; addr < end; addr += 64)
		asm volatile("dc civac, %0" :: "r"(addr) : "memory");
	dsb(sy);
#else
	wmb();
#endif
}

static uat_iopte uat_install_table(uat_iopte *table, uat_iopte *ptep)
{
	uat_iopte new, prev;

	new = (virt_to_phys(table) & APPLE_UAT_PTE_ADDR_MASK) |
	      APPLE_UAT_PTE_TYPE_TABLE;

	/* Ensure the zeroed child table is visible to the UAT walker before linking it. */
	uat_sync_pte_range(table, APPLE_UAT_PAGE_SIZE);

	prev = cmpxchg64_relaxed(ptep, 0, new);
	if (!prev)
		uat_sync_pte_range(ptep, sizeof(*ptep));

	return prev;
}

static uat_iopte *uat_walk_or_alloc_l2(struct apple_uat_io_pgtable *data,
				       unsigned long iova, gfp_t gfp)
{
	uat_iopte *ptep, *cptep;
	uat_iopte pte;

	ptep = &data->pgd[uat_l0_index(iova)];
	pte = READ_ONCE(*ptep);
	if (!pte) {
		cptep = iommu_alloc_pages_sz(gfp, APPLE_UAT_PAGE_SIZE);
		if (!cptep)
			return NULL;

		if (uat_install_table(cptep, ptep))
			iommu_free_pages(cptep);

		pte = READ_ONCE(*ptep);
	}

	ptep = &uat_iopte_deref(pte)[uat_l1_index(iova)];
	pte = READ_ONCE(*ptep);
	if (!pte) {
		cptep = iommu_alloc_pages_sz(gfp, APPLE_UAT_PAGE_SIZE);
		if (!cptep)
			return NULL;

		if (uat_install_table(cptep, ptep))
			iommu_free_pages(cptep);

		pte = READ_ONCE(*ptep);
	}

	return uat_iopte_deref(pte);
}

static uat_iopte *uat_walk_l2(struct apple_uat_io_pgtable *data,
			      unsigned long iova)
{
	uat_iopte pte;

	pte = READ_ONCE(data->pgd[uat_l0_index(iova)]);
	if (!(pte & APPLE_UAT_PTE_VALID))
		return NULL;

	pte = READ_ONCE(uat_iopte_deref(pte)[uat_l1_index(iova)]);
	if (!(pte & APPLE_UAT_PTE_VALID))
		return NULL;

	return uat_iopte_deref(pte);
}

static int apple_uat_map_pages(struct io_pgtable_ops *ops, unsigned long iova,
			       phys_addr_t paddr, size_t pgsize, size_t pgcount,
			       int iommu_prot, gfp_t gfp, size_t *mapped)
{
	struct apple_uat_io_pgtable *data = io_pgtable_ops_to_data(ops);
	struct io_pgtable_cfg *cfg = &data->iop.cfg;
	bool no_warn = cfg->quirks & IO_PGTABLE_QUIRK_NO_WARN;
	unsigned int idx, num_entries, i;
	uat_iopte *l2, prot;

	if (WARN_ON(pgsize != APPLE_UAT_PAGE_SIZE || !pgcount))
		return -EINVAL;

	if (iova >= (1ULL << cfg->ias) || (iova & (APPLE_UAT_PAGE_SIZE - 1)))
		return -EINVAL;

	if (!(iommu_prot & (IOMMU_READ | IOMMU_WRITE)))
		return -EINVAL;

	idx = uat_l2_index(iova);
	num_entries = min_t(unsigned int, pgcount,
			    APPLE_UAT_PTES_PER_TABLE - idx);

	if ((u64)iova + (u64)num_entries * APPLE_UAT_PAGE_SIZE > (1ULL << cfg->ias))
		return -EINVAL;

	if ((paddr & (APPLE_UAT_PAGE_SIZE - 1)) ||
	    ((paddr + (phys_addr_t)(num_entries - 1) * APPLE_UAT_PAGE_SIZE) >> cfg->oas))
		return -ERANGE;

	l2 = uat_walk_or_alloc_l2(data, iova, gfp);
	if (!l2)
		return -ENOMEM;

	for (i = 0; i < num_entries; i++) {
		if (READ_ONCE(l2[idx + i]) & APPLE_UAT_PTE_VALID) {
			if (!no_warn)
				WARN_ON(1);
			return -EEXIST;
		}
	}

	prot = uat_prot_to_pte(iommu_prot);
	for (i = 0; i < num_entries; i++) {
		phys_addr_t pa = paddr + (phys_addr_t)i * APPLE_UAT_PAGE_SIZE;

		WRITE_ONCE(l2[idx + i],
			   (pa & APPLE_UAT_PTE_ADDR_MASK) | prot);
	}

	/* Ensure all leaf PTE writes are visible to the GPU UAT walker. */
	uat_sync_pte_range(&l2[idx], (size_t)num_entries * sizeof(*l2));

	if (mapped)
		*mapped += (size_t)num_entries * APPLE_UAT_PAGE_SIZE;

	return 0;
}

static size_t apple_uat_unmap_pages(struct io_pgtable_ops *ops,
				    unsigned long iova, size_t pgsize,
				    size_t pgcount,
				    struct iommu_iotlb_gather *gather)
{
	struct apple_uat_io_pgtable *data = io_pgtable_ops_to_data(ops);
	struct io_pgtable_cfg *cfg = &data->iop.cfg;
	bool no_warn = cfg->quirks & IO_PGTABLE_QUIRK_NO_WARN;
	unsigned int idx, num_entries, i;
	uat_iopte *l2;

	if (WARN_ON(pgsize != APPLE_UAT_PAGE_SIZE || !pgcount))
		return 0;

	if (iova >= (1ULL << cfg->ias) || (iova & (APPLE_UAT_PAGE_SIZE - 1)))
		return 0;

	l2 = uat_walk_l2(data, iova);
	if (!l2) {
		if (!no_warn)
			WARN_ON(1);
		return 0;
	}

	idx = uat_l2_index(iova);
	num_entries = min_t(unsigned int, pgcount,
			    APPLE_UAT_PTES_PER_TABLE - idx);

	if ((u64)iova + (u64)num_entries * APPLE_UAT_PAGE_SIZE > (1ULL << cfg->ias))
		return 0;

	for (i = 0; i < num_entries; i++) {
		if (!(READ_ONCE(l2[idx + i]) & APPLE_UAT_PTE_VALID)) {
			if (!no_warn)
				WARN_ON(1);
			break;
		}
		WRITE_ONCE(l2[idx + i], 0);
		if (!iommu_iotlb_gather_queued(gather))
			io_pgtable_tlb_add_page(&data->iop, gather,
						iova + (unsigned long)i * pgsize,
						pgsize);
	}

	if (i > 0)
		uat_sync_pte_range(&l2[idx], (size_t)i * sizeof(*l2));

	return (size_t)i * APPLE_UAT_PAGE_SIZE;
}

static phys_addr_t apple_uat_iova_to_phys(struct io_pgtable_ops *ops,
					  unsigned long iova)
{
	struct apple_uat_io_pgtable *data = io_pgtable_ops_to_data(ops);
	struct io_pgtable_cfg *cfg = &data->iop.cfg;
	uat_iopte *l2, pte;

	if (iova >= (1ULL << cfg->ias))
		return 0;

	l2 = uat_walk_l2(data, iova);
	if (!l2)
		return 0;

	pte = READ_ONCE(l2[uat_l2_index(iova)]);
	if (!(pte & APPLE_UAT_PTE_VALID))
		return 0;

	return (pte & APPLE_UAT_PTE_ADDR_MASK) |
	       (iova & (APPLE_UAT_PAGE_SIZE - 1));
}

static struct io_pgtable *
apple_uat_alloc_pgtable(struct io_pgtable_cfg *cfg, void *cookie)
{
	struct apple_uat_io_pgtable *data;

	if (!cfg->coherent_walk)
		return NULL;

	if ((cfg->ias != 39 && cfg->ias != 40 && cfg->ias != 42) ||
	    cfg->oas > 42 || cfg->oas < 36)
		return NULL;

	if (cfg->pgsize_bitmap != APPLE_UAT_PAGE_SIZE)
		return NULL;

	if (cfg->quirks & ~IO_PGTABLE_QUIRK_NO_WARN)
		return NULL;

	data = kzalloc_obj(*data);
	if (!data)
		return NULL;

	data->pgd = iommu_alloc_pages_sz(GFP_KERNEL, APPLE_UAT_PAGE_SIZE);
	if (!data->pgd) {
		kfree(data);
		return NULL;
	}

	if (virt_to_phys(data->pgd) & ~APPLE_UAT_PTE_ADDR_MASK) {
		iommu_free_pages(data->pgd);
		kfree(data);
		return NULL;
	}

	/* Ensure the zeroed root table is visible before exposing its TTBR. */
	uat_sync_pte_range(data->pgd, APPLE_UAT_PAGE_SIZE);

	cfg->apple_uat_cfg.ttbr = virt_to_phys(data->pgd);

	data->iop.ops = (struct io_pgtable_ops) {
		.map_pages	= apple_uat_map_pages,
		.unmap_pages	= apple_uat_unmap_pages,
		.iova_to_phys	= apple_uat_iova_to_phys,
	};

	return &data->iop;
}

static void apple_uat_free_pgtable(struct io_pgtable *iop)
{
	struct apple_uat_io_pgtable *data = io_pgtable_to_data(iop);
	unsigned int i0, i1;

	for (i0 = 0; i0 < APPLE_UAT_L0_ENTRIES; i0++) {
		uat_iopte e0 = data->pgd[i0];
		uat_iopte *l1;

		if (!(e0 & APPLE_UAT_PTE_VALID))
			continue;

		l1 = uat_iopte_deref(e0);
		for (i1 = 0; i1 < APPLE_UAT_PTES_PER_TABLE; i1++) {
			uat_iopte e1 = l1[i1];

			if (e1 & APPLE_UAT_PTE_VALID)
				iommu_free_pages(uat_iopte_deref(e1));
		}
		iommu_free_pages(l1);
	}

	iommu_free_pages(data->pgd);
	kfree(data);
}

struct io_pgtable_init_fns io_pgtable_apple_uat_init_fns = {
	.alloc	= apple_uat_alloc_pgtable,
	.free	= apple_uat_free_pgtable,
};
