// SPDX-License-Identifier: GPL-2.0-only
/* Shared physical-controller lifetime, independent of any one PCI function. */
#include <linux/delay.h>
#include <linux/list.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/of.h>
#include <linux/of_platform.h>
#include <linux/platform_device.h>
#include <linux/pci.h>
#include <linux/pci-pwrctrl.h>
#include <linux/pm_runtime.h>
#include <linux/slab.h>
#include <linux/workqueue.h>
#include "centauri_glue.h"

struct centauri_reset {
	struct list_head node;
	struct work_struct work;
	struct pci_dev *root;
	/* Retains the empty subordinate bus even after this function is removed. */
	struct pci_dev *anchor;
	bool resetting;
	bool queued;
};

static LIST_HEAD(centauri_controllers);
static DEFINE_MUTEX(centauri_controllers_lock);
static struct workqueue_struct *centauri_reset_wq;
static bool centauri_stopping;

/* All functions share one physical chip-enable line. Reset only after every
 * function has stopped and released DMA. Never reset an unrelated endpoint.
 * The caller owns the controller's resetting flag for the complete operation.
 */
static int centauri_reset_controller(struct centauri_reset *reset)
{
	struct pci_dev *root = reset->root, *child, *next;
	struct pci_bus *bus = reset->anchor->bus;
	u32 identity;
	int error;

	if (!device_is_registered(&root->dev) || pci_dev_is_disconnected(root))
		return -ENODEV;
	error = pm_runtime_resume_and_get(&root->dev);
	if (error < 0)
		return error;
	pci_lock_rescan_remove();
	/* Device references preserve allocations, not the live PCI topology. */
	if (!device_is_registered(&root->dev) || pci_dev_is_disconnected(root) ||
	    root->subordinate != bus || !device_is_registered(&bus->dev)) {
		error = -ENODEV;
		goto unlock;
	}
	list_for_each_entry(child, &bus->devices, bus_list) {
		if (PCI_SLOT(child->devfn) != PCI_SLOT(reset->anchor->devfn) ||
		    child->vendor != PCI_VENDOR_ID_APPLE ||
		    child->device < 0x1900 || child->device > 0x1903) {
			error = -EBUSY;
			goto unlock;
		}
	}
	list_for_each_entry_safe(child, next, &bus->devices, bus_list)
		pci_stop_and_remove_bus_device(child);

	/* Operate on this root port and its fixed-regulator provider only.
	 * Its pwrctrl provider retains exclusive ownership of enable GPIO/rails.
	 * A PCIe FLR or PERST alone does not restart the common N1 firmware.
	 */
	pci_pwrctrl_power_off_device(root->dev.of_node);
	msleep(100);
	error = pci_pwrctrl_power_on_device(root->dev.of_node);
	if (error)
		goto unlock;
	pci_dev_lock(root);
	error = pci_save_state(root);
	pci_dev_unlock(root);
	if (error)
		goto unlock;
	error = pci_reset_bus(reset->anchor);
	if (error)
		goto unlock;
	/* Confirm that this was a cold chip reset before allowing a fresh DMA
	 * owner to bind. Do not adopt the previous runtime's IPC pointers.
	 */
	error = pci_bus_read_config_dword(bus, reset->anchor->devfn,
					  PCI_VENDOR_ID, &identity);
	if (error) {
		error = pcibios_err_to_errno(error);
		goto unlock;
	}
	if (identity != 0x1900106b) {
		error = -EIO;
		goto unlock;
	}
	pci_rescan_bus(bus);
	dev_info(&root->dev, "N1 cold controller reset completed\n");
unlock:
	pci_unlock_rescan_remove();
	pm_runtime_put(&root->dev);
	return error;
}

/* Keep the retained empty bus recoverable across transient PM/probe or PCI
 * device-lock contention. Permanent hardware/identity errors stay offline.
 */
static int centauri_reset_retry(struct centauri_reset *reset)
{
	int error;

	for (int attempt = 0; attempt < 3; attempt++) {
		error = centauri_reset_controller(reset);
		if (error != -EAGAIN && error != -EPROBE_DEFER)
			return error;
		msleep(100);
	}
	return error;
}

static void centauri_reset_work(struct work_struct *work)
{
	struct centauri_reset *reset = container_of(work, struct centauri_reset, work);
	int error = 0;
	bool stopping;

	mutex_lock(&centauri_controllers_lock);
	reset->queued = false;
	reset->resetting = true;
	stopping = centauri_stopping;
	mutex_unlock(&centauri_controllers_lock);
	if (!stopping)
		error = centauri_reset_retry(reset);
	mutex_lock(&centauri_controllers_lock);
	reset->resetting = false;
	mutex_unlock(&centauri_controllers_lock);
	if (error)
		dev_err(&reset->root->dev, "N1 controller recovery failed: %d\n", error);
	module_put(THIS_MODULE);
}

int centauri_reset_track(struct pci_dev *pdev)
{
	struct centauri_reset *reset;
	struct pci_dev *root = pdev->bus->self;
	struct platform_device *power;
	int error;

	if (!root || !root->dev.of_node ||
	    !of_property_present(root->dev.of_node, "power-supply"))
		return -EOPNOTSUPP;
	/* The generic helpers tolerate absent providers. This controller cannot:
	 * without owned chip enable, runtime IPC cannot be restarted safely.
	 */
	power = of_find_device_by_node(root->dev.of_node);
	if (!power)
		return -EPROBE_DEFER;
	device_lock(&power->dev);
	if (!device_is_bound(&power->dev))
		error = -EPROBE_DEFER;
	else if (!device_link_add(&pdev->dev, &power->dev,
				  DL_FLAG_AUTOREMOVE_CONSUMER))
		error = -ENOMEM;
	else
		error = 0;
	device_unlock(&power->dev);
	platform_device_put(power);
	if (error)
		return error;
	mutex_lock(&centauri_controllers_lock);
	list_for_each_entry(reset, &centauri_controllers, node) {
		if (reset->root == root) {
			mutex_unlock(&centauri_controllers_lock);
			return 0;
		}
	}
	reset = kzalloc_obj(*reset);
	if (!reset) {
		mutex_unlock(&centauri_controllers_lock);
		return -ENOMEM;
	}
	reset->root = pci_dev_get(root);
	reset->anchor = pci_dev_get(pdev);
	INIT_WORK(&reset->work, centauri_reset_work);
	list_add_tail(&reset->node, &centauri_controllers);
	mutex_unlock(&centauri_controllers_lock);
	return 0;
}

void centauri_reset_request(struct pci_dev *pdev)
{
	struct centauri_reset *reset;

	mutex_lock(&centauri_controllers_lock);
	list_for_each_entry(reset, &centauri_controllers, node) {
		if (reset->root != pdev->bus->self)
			continue;
		if (centauri_stopping || reset->resetting || reset->queued)
			break;
		/* Work must not outlive the module or its C/Rust registrations. */
		if (!try_module_get(THIS_MODULE))
			break;
		reset->queued = true;
		queue_work(centauri_reset_wq, &reset->work);
		break;
	}
	mutex_unlock(&centauri_controllers_lock);
}

void centauri_queue_transition(struct work_struct *work)
{
	queue_work(centauri_reset_wq, work);
}

int centauri_reset_init(void)
{
	centauri_stopping = false;
	centauri_reset_wq = alloc_ordered_workqueue("centauri-reset", WQ_FREEZABLE);
	return centauri_reset_wq ? 0 : -ENOMEM;
}

void centauri_reset_quiesce(void)
{
	mutex_lock(&centauri_controllers_lock);
	centauri_stopping = true;
	mutex_unlock(&centauri_controllers_lock);
	flush_workqueue(centauri_reset_wq);
}

/* Called after ALL three PCI drivers have been unregistered. Leave a cold
 * bootstrap function enumerated so a later module load starts from scratch.
 */
void centauri_reset_exit(void)
{
	struct centauri_reset *reset, *next;

	list_for_each_entry_safe(reset, next, &centauri_controllers, node) {
		int error = centauri_reset_retry(reset);

		if (error && error != -ENODEV)
			dev_err(&reset->root->dev, "N1 final controller reset failed: %d\n", error);
		list_del(&reset->node);
		pci_dev_put(reset->anchor);
		pci_dev_put(reset->root);
		kfree(reset);
	}
	destroy_workqueue(centauri_reset_wq);
	centauri_reset_wq = NULL;
}
