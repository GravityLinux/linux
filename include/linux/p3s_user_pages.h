/* SPDX-License-Identifier: GPL-2.0 */
#ifndef _LINUX_P3S_USER_PAGES_H
#define _LINUX_P3S_USER_PAGES_H

/*
 * <linux/p3s_user_pages.h> must ONLY be included as the last header in
 * C source files (.c) that opt into dynamic PAGE_SIZE for user address
 * spaces. It must NEVER be included in header files (.h).
 *
 * fs/compat_binfmt_elf.c defines ELF_COMPAT and includes fs/binfmt_elf.c,
 * which raises the include level, so the check is skipped there.
 */
#if !defined(ELF_COMPAT) && defined(__INCLUDE_LEVEL__) && __INCLUDE_LEVEL__ > 1
#error "Must not include <linux/p3s_user_pages.h> from header files"
#endif

#include <linux/p3s.h>
#ifdef CONFIG_ARM64
#include <asm/p3s.h>
#include <asm/p3s/mmu.h>
#endif

#if defined(CONFIG_ARM64_PER_PROCESS_PAGE_SIZE) && !defined(__ASSEMBLY__)

/* Redefining PAGE_SHIFT and PAGE_SIZE automatically makes PAGE_SHIFT-derived macros dynamic. */
#undef PAGE_SHIFT
#undef PAGE_SIZE
#undef PTRS_PER_PGD
#undef TASK_SIZE
#undef STACK_TOP
#undef DEFAULT_MAP_WINDOW
#undef TASK_UNMAPPED_BASE
#undef STACK_TOP_MAX

#define PAGE_SHIFT		mm_pte_shift(p3s_current_mm())
#define PAGE_SIZE		(1UL << PAGE_SHIFT)
#define PTRS_PER_PGD		PTRS_PER_PTE
#define TASK_SIZE		mm_task_size(p3s_current_mm())
#define STACK_TOP		mm_stack_top(p3s_current_mm())
#define DEFAULT_MAP_WINDOW	mm_default_map_window(p3s_current_mm())
#define TASK_UNMAPPED_BASE	mm_task_unmapped_base(p3s_current_mm())
#define STACK_TOP_MAX		mm_stack_top_max(p3s_current_mm())

#undef PFN_PHYS
#undef PHYS_PFN
#define PFN_PHYS(x)		((phys_addr_t)(x) << PAGE_SHIFT_KERNEL)
#define PHYS_PFN(x)		((unsigned long)((x) >> PAGE_SHIFT_KERNEL))

#undef pte_index
#define pte_index(addr)		(((addr) >> PAGE_SHIFT) & (PTRS_PER_PTE - 1))

#undef pmd_index
#define pmd_index(addr)		(((addr) >> PMD_SHIFT) & (PTRS_PER_PMD - 1))

#undef pud_index
#define pud_index(addr)		(((addr) >> PUD_SHIFT) & (PTRS_PER_PUD - 1))

/*
 * pte_table_clamped_end() is a header inline built with the native page
 * table geometry. Clamp to the PTE table of the current mm instead.
 */
#define pte_table_clamped_end(addr, end) \
	mm_pmd_addr_end(p3s_current_mm(), (addr), (end))

#undef pmd_offset
#define pmd_offset(pud, addr)	(pud_pgtable(*(pud)) + pmd_index(addr))

#undef pgd_offset
#define pgd_offset(mm, addr) ({ \
	p3s_assert_matching_pte_shift(mm); \
	mm_pgd_offset((mm), (addr)); \
})

/*
 * In opt-in translation units, assert that the active P3S context matches the
 * VMA's mm_struct before delegating to the underlying inline function.
 * Parenthesizing (vma_...) prevents recursive macro expansion.
 */
#define vma_is_p3s_4k(vma) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_is_p3s_4k)(vma); \
})
#define vma_pages(vma) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	vma_nr_ptes(vma); \
})
#define vma_page_size(vma) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_page_size)(vma); \
})
#define vma_page_mask(vma) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_page_mask)(vma); \
})
#define vma_offset_in_page(vma, addr) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_offset_in_page)((vma), (addr)); \
})
#define vma_slice_off(vma) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_slice_off)(vma); \
})
#define vma_slice_offset(vma, addr) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_slice_offset)((vma), (addr)); \
})
#define vma_folio_offset(vma, addr) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_folio_offset)((vma), (addr)); \
})
#define vma_file_offset(vma) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_file_offset)(vma); \
})
#define vma_linear_page_index(vma, addr) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_linear_page_index)((vma), (addr)); \
})
#define vma_folio_slice_bounds(vma, addr, nr_slices, start_addr) ({ \
	p3s_assert_matching_pte_shift((vma)->vm_mm); \
	(vma_folio_slice_bounds)((vma), (addr), (nr_slices), (start_addr)); \
})

#endif /* CONFIG_ARM64_PER_PROCESS_PAGE_SIZE */

#endif /* _LINUX_P3S_USER_PAGES_H */
