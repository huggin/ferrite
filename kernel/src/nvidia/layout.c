/*
 * Struct layout probe, compiled and run on the build host by build.rs.
 * Prints exact Rust constants (sizes & offsets of NVIDIA's RM, NVKMS, and KAPI
 * structs) directly from NVIDIA's 620.73.04 headers.
 */
#include <stdio.h>
#include <stddef.h>
#include "nv.h"
#include "nv-ioctl.h"
#include "nv-ioctl-numa.h"
#include "nv-gpu-info.h"
#include "nvkms-ioctl.h"
#include "nvkms-kapi.h"

#define C(name, v) printf("pub const %s: usize = %zu;\n", name, (size_t)(v))

int main(void)
{
    /* nv_state_t */
    C("NV_STATE_SIZE", sizeof(nv_state_t));
    C("NV_STATE_PRIV", offsetof(nv_state_t, priv));
    C("NV_STATE_OS_STATE", offsetof(nv_state_t, os_state));
    C("NV_STATE_FLAGS", offsetof(nv_state_t, flags));
    C("NV_STATE_GPU_ID", offsetof(nv_state_t, gpu_id));
    C("NV_STATE_CPU_NUMA_NODE_ID", offsetof(nv_state_t, cpu_numa_node_id));
    C("NV_STATE_PCI_INFO", offsetof(nv_state_t, pci_info));
    C("NV_STATE_SUBSYSTEM_ID", offsetof(nv_state_t, subsystem_id));
    C("NV_STATE_SUBSYSTEM_VENDOR", offsetof(nv_state_t, subsystem_vendor));
    C("NV_STATE_HANDLE", offsetof(nv_state_t, handle));
    C("NV_STATE_BARS", offsetof(nv_state_t, bars));
    C("NV_STATE_REGS", offsetof(nv_state_t, regs));
    C("NV_STATE_FB", offsetof(nv_state_t, fb));
    C("NV_STATE_UD", offsetof(nv_state_t, ud));
    C("NV_STATE_INTERRUPT_LINE", offsetof(nv_state_t, interrupt_line));
    C("NV_STATE_DMA_MASK", offsetof(nv_state_t, dma_mask));
    C("NV_STATE_PRIMARY_VGA", offsetof(nv_state_t, primary_vga));
    C("NV_STATE_RC_TIMER_ENABLED", offsetof(nv_state_t, rc_timer_enabled));
    C("NV_STATE_DMA_DEV", offsetof(nv_state_t, dma_dev));
    C("NV_STATE_QUEUE", offsetof(nv_state_t, queue));
    C("NV_STATE_REQUEST_FIRMWARE", offsetof(nv_state_t, request_firmware));
    C("NV_STATE_REMOVED", offsetof(nv_state_t, removed));
    C("NV_STATE_COHERENT", offsetof(nv_state_t, coherent));
    C("NV_STATE_UUID_VALID", offsetof(nv_state_t, nv_uuid_cache.valid));
    C("NV_STATE_UUID", offsetof(nv_state_t, nv_uuid_cache.uuid));
    C("NV_STATE_VBIOS_VERSION", offsetof(nv_state_t, cached_gpu_info.vbios_version));

    /* nv_state_t::flags bits */
    C("NV_FLAG_INITIALIZED_VAL", NV_FLAG_INITIALIZED);
    C("NV_FLAG_CONTROL_VAL", NV_FLAG_CONTROL);
    C("NV_FLAG_USES_MSI_VAL", NV_FLAG_USES_MSI);
    C("NV_FLAG_USES_MSIX_VAL", NV_FLAG_USES_MSIX);

    /* nv_pci_info_t */
    C("NV_PCI_INFO_SIZE", sizeof(nv_pci_info_t));
    C("NV_PCI_INFO_DOMAIN", offsetof(nv_pci_info_t, domain));
    C("NV_PCI_INFO_BUS", offsetof(nv_pci_info_t, bus));
    C("NV_PCI_INFO_SLOT", offsetof(nv_pci_info_t, slot));
    C("NV_PCI_INFO_FUNCTION", offsetof(nv_pci_info_t, function));
    C("NV_PCI_INFO_VENDOR_ID", offsetof(nv_pci_info_t, vendor_id));
    C("NV_PCI_INFO_DEVICE_ID", offsetof(nv_pci_info_t, device_id));

    /* nv_aperture_t & BAR indices */
    C("NV_APERTURE_SIZE", sizeof(nv_aperture_t));
    C("NV_APERTURE_CPU_ADDRESS", offsetof(nv_aperture_t, cpu_address));
    C("NV_APERTURE_LEN", offsetof(nv_aperture_t, size));
    C("NV_APERTURE_OFFSET", offsetof(nv_aperture_t, offset));
    C("NV_APERTURE_MAP", offsetof(nv_aperture_t, map));
    C("NV_APERTURE_MAP_U", offsetof(nv_aperture_t, map_u));
    C("NV_GPU_NUM_BARS", NV_GPU_NUM_BARS);
    C("NV_GPU_BAR_INDEX_REGS", NV_GPU_BAR_INDEX_REGS);
    C("NV_GPU_BAR_INDEX_FB", NV_GPU_BAR_INDEX_FB);
    C("NV_GPU_BAR_INDEX_IMEM", NV_GPU_BAR_INDEX_IMEM);

    /* nv_dma_device_t is OS-private (opaque to nv-kernel.o) */

    /* nv_gpu_info_t (for nvkms_enumerate_gpus) */
    C("NV_GPU_INFO_SIZE", sizeof(nv_gpu_info_t));
    C("NV_GPU_INFO_GPU_ID", offsetof(nv_gpu_info_t, gpu_id));
    C("NV_GPU_INFO_PCI_DOMAIN", offsetof(nv_gpu_info_t, pci_info.domain));
    C("NV_GPU_INFO_PCI_BUS", offsetof(nv_gpu_info_t, pci_info.bus));
    C("NV_GPU_INFO_PCI_SLOT", offsetof(nv_gpu_info_t, pci_info.slot));
    C("NV_GPU_INFO_PCI_FUNC", offsetof(nv_gpu_info_t, pci_info.function));
    C("NV_GPU_INFO_OS_DEV_PTR", offsetof(nv_gpu_info_t, os_device_ptr));

    /* nv_file_private_t & nv_event_t */
    C("NVFP_SIZE", sizeof(nv_file_private_t));
    C("NVFP_CTL_NVFP", offsetof(nv_file_private_t, ctl_nvfp));
    C("NVFP_REGISTER_OR_REFCOUNT", offsetof(nv_file_private_t, register_or_refcount));
    C("NVFP_EVENT_POSTING_REFCOUNT", offsetof(nv_file_private_t, event_posting_refcount));
    C("NV_EVENT_SIZE", sizeof(nv_event_t));
    C("NV_EVENT_NVFP", offsetof(nv_event_t, nvfp));
    C("NV_EVENT_HOBJECT", offsetof(nv_event_t, hObject));
    C("NV_EVENT_INDEX", offsetof(nv_event_t, index));
    C("NV_EVENT_INFO32", offsetof(nv_event_t, info32));
    C("NV_EVENT_INFO16", offsetof(nv_event_t, info16));

    /* ioctl structs */
    C("CARD_INFO_SIZE", sizeof(nv_ioctl_card_info_t));
    C("CARD_INFO_VALID", offsetof(nv_ioctl_card_info_t, valid));
    C("CARD_INFO_PCI_INFO", offsetof(nv_ioctl_card_info_t, pci_info));
    C("CARD_INFO_GPU_ID", offsetof(nv_ioctl_card_info_t, gpu_id));
    C("CARD_INFO_INTERRUPT_LINE", offsetof(nv_ioctl_card_info_t, interrupt_line));
    C("CARD_INFO_REG_ADDRESS", offsetof(nv_ioctl_card_info_t, reg_address));
    C("CARD_INFO_REG_SIZE", offsetof(nv_ioctl_card_info_t, reg_size));
    C("CARD_INFO_FB_ADDRESS", offsetof(nv_ioctl_card_info_t, fb_address));
    C("CARD_INFO_FB_SIZE", offsetof(nv_ioctl_card_info_t, fb_size));
    C("CARD_INFO_MINOR_NUMBER", offsetof(nv_ioctl_card_info_t, minor_number));
    C("RM_API_VERSION_SIZE", sizeof(nv_ioctl_rm_api_version_t));
    C("XFER_SIZE", sizeof(nv_ioctl_xfer_t));
    C("QUERY_DEVICE_INTR_SIZE", sizeof(nv_ioctl_query_device_intr_t));
    C("SYS_PARAMS_SIZE", sizeof(nv_ioctl_sys_params_t));
    C("EXPORT_TO_DMABUF_FD_SIZE", sizeof(nv_ioctl_export_to_dma_buf_fd_t));
    C("WAIT_OPEN_COMPLETE_SIZE", sizeof(nv_ioctl_wait_open_complete_t));
    C("NUMA_INFO_SIZE", sizeof(nv_ioctl_numa_info_t));
    C("SET_NUMA_STATUS_SIZE", sizeof(nv_ioctl_set_numa_status_t));
    C("ABSOLUTE_MAX_IOCTL_SIZE", NV_ABSOLUTE_MAX_IOCTL_SIZE);

    /* mmap context */
    C("MAPPING_NODE_PRANGES", offsetof(nv_alloc_mapping_list_node_t, context.memArea.pRanges));
    C("MAPPING_NODE_NUM_RANGES", offsetof(nv_alloc_mapping_list_node_t, context.memArea.numRanges));
    C("MAPPING_NODE_ALLOC", offsetof(nv_alloc_mapping_list_node_t, context.alloc));
    C("MAPPING_NODE_PAGE_INDEX", offsetof(nv_alloc_mapping_list_node_t, context.page_index));
    C("MAPPING_NODE_PROT", offsetof(nv_alloc_mapping_list_node_t, context.prot));
    C("MAPPING_NODE_VALID", offsetof(nv_alloc_mapping_list_node_t, context.valid));
    C("MAPPING_NODE_CACHING", offsetof(nv_alloc_mapping_list_node_t, context.caching));
    C("MAPPING_NODE_NEXT", offsetof(nv_alloc_mapping_list_node_t, pNext));
    C("MEMORY_RANGE_SIZE", sizeof(MemoryRange));
    C("MEMORY_RANGE_START", offsetof(MemoryRange, start));
    C("MEMORY_RANGE_LEN", offsetof(MemoryRange, size));

    /* NVKMS KAPI table & key structs */
    C("NVKMS_KAPI_FUNCS_SIZE", sizeof(struct NvKmsKapiFunctionsTable));
    C("NVKMS_KAPI_FN_VERSION", offsetof(struct NvKmsKapiFunctionsTable, versionString));
    C("NVKMS_KAPI_FN_ENUMERATE_GPUS", offsetof(struct NvKmsKapiFunctionsTable, enumerateGpus));
    C("NVKMS_KAPI_FN_ALLOC_DEV", offsetof(struct NvKmsKapiFunctionsTable, allocateDevice));
    C("NVKMS_KAPI_FN_FREE_DEV", offsetof(struct NvKmsKapiFunctionsTable, freeDevice));
    C("NVKMS_KAPI_FN_GRAB_OWNERSHIP", offsetof(struct NvKmsKapiFunctionsTable, grabOwnership));
    C("NVKMS_KAPI_FN_RELEASE_OWNERSHIP", offsetof(struct NvKmsKapiFunctionsTable, releaseOwnership));
    C("NVKMS_KAPI_FN_GRANT_PERMS", offsetof(struct NvKmsKapiFunctionsTable, grantPermissions));
    C("NVKMS_KAPI_FN_REVOKE_PERMS", offsetof(struct NvKmsKapiFunctionsTable, revokePermissions));
    C("NVKMS_KAPI_FN_GRANT_SUB_OWNER", offsetof(struct NvKmsKapiFunctionsTable, grantSubOwnership));
    C("NVKMS_KAPI_FN_REVOKE_SUB_OWNER", offsetof(struct NvKmsKapiFunctionsTable, revokeSubOwnership));
    C("NVKMS_KAPI_FN_DECLARE_EVENT", offsetof(struct NvKmsKapiFunctionsTable, declareEventInterest));
    C("NVKMS_KAPI_FN_GET_DEV_RES", offsetof(struct NvKmsKapiFunctionsTable, getDeviceResourcesInfo));
    C("NVKMS_KAPI_FN_GET_DISPLAYS", offsetof(struct NvKmsKapiFunctionsTable, getDisplays));
    C("NVKMS_KAPI_FN_GET_CONN_INFO", offsetof(struct NvKmsKapiFunctionsTable, getConnectorInfo));
    C("NVKMS_KAPI_FN_GET_STATIC_DPY", offsetof(struct NvKmsKapiFunctionsTable, getStaticDisplayInfo));
    C("NVKMS_KAPI_FN_GET_DYN_DPY", offsetof(struct NvKmsKapiFunctionsTable, getDynamicDisplayInfo));
    C("NVKMS_KAPI_FN_ALLOC_MEM", offsetof(struct NvKmsKapiFunctionsTable, allocateMemory));
    C("NVKMS_KAPI_FN_IMPORT_MEM", offsetof(struct NvKmsKapiFunctionsTable, importMemory));
    C("NVKMS_KAPI_FN_DUP_MEM", offsetof(struct NvKmsKapiFunctionsTable, dupMemory));
    C("NVKMS_KAPI_FN_EXPORT_MEM", offsetof(struct NvKmsKapiFunctionsTable, exportMemory));
    C("NVKMS_KAPI_FN_FREE_MEM", offsetof(struct NvKmsKapiFunctionsTable, freeMemory));
    C("NVKMS_KAPI_FN_MAP_MEM", offsetof(struct NvKmsKapiFunctionsTable, mapMemory));
    C("NVKMS_KAPI_FN_UNMAP_MEM", offsetof(struct NvKmsKapiFunctionsTable, unmapMemory));
    C("NVKMS_KAPI_FN_IS_VIDMEM", offsetof(struct NvKmsKapiFunctionsTable, isVidmem));
    C("NVKMS_KAPI_FN_IS_CONTIG", offsetof(struct NvKmsKapiFunctionsTable, isContiguous));
    C("NVKMS_KAPI_FN_GC6_INC", offsetof(struct NvKmsKapiFunctionsTable, gc6BlockerRefCntInc));
    C("NVKMS_KAPI_FN_GC6_DEC", offsetof(struct NvKmsKapiFunctionsTable, gc6BlockerRefCntDec));
    C("NVKMS_KAPI_FN_CREATE_SURF", offsetof(struct NvKmsKapiFunctionsTable, createSurface));
    C("NVKMS_KAPI_FN_DESTROY_SURF", offsetof(struct NvKmsKapiFunctionsTable, destroySurface));
    C("NVKMS_KAPI_FN_GET_DPY_MODE", offsetof(struct NvKmsKapiFunctionsTable, getDisplayMode));
    C("NVKMS_KAPI_FN_VALIDATE_MODE", offsetof(struct NvKmsKapiFunctionsTable, validateDisplayMode));
    C("NVKMS_KAPI_FN_APPLY_MODESET", offsetof(struct NvKmsKapiFunctionsTable, applyModeSetConfig));
    C("NVKMS_KAPI_FN_GET_MEM_PAGES", offsetof(struct NvKmsKapiFunctionsTable, getMemoryPages));
    C("NVKMS_KAPI_FN_FREE_MEM_PAGES", offsetof(struct NvKmsKapiFunctionsTable, freeMemoryPages));
    C("NVKMS_KAPI_FN_IMPORT_SEMSURF", offsetof(struct NvKmsKapiFunctionsTable, importSemaphoreSurface));
    C("NVKMS_KAPI_FN_FREE_SEMSURF", offsetof(struct NvKmsKapiFunctionsTable, freeSemaphoreSurface));
    C("NVKMS_KAPI_FN_REG_SEM_CB", offsetof(struct NvKmsKapiFunctionsTable, registerSemaphoreSurfaceCallback));
    C("NVKMS_KAPI_FN_UNREG_SEM_CB", offsetof(struct NvKmsKapiFunctionsTable, unregisterSemaphoreSurfaceCallback));
    C("NVKMS_KAPI_FN_SET_SEM_VAL", offsetof(struct NvKmsKapiFunctionsTable, setSemaphoreSurfaceValue));
    C("NVKMS_KAPI_FN_TRY_INIT_DISP_SEM", offsetof(struct NvKmsKapiFunctionsTable, tryInitDisplaySemaphore));
    C("NVKMS_KAPI_FN_SIGNAL_DISP_SEM", offsetof(struct NvKmsKapiFunctionsTable, signalDisplaySemaphore));
    C("NVKMS_KAPI_FN_CANCEL_DISP_SEM", offsetof(struct NvKmsKapiFunctionsTable, cancelDisplaySemaphore));
    C("NVKMS_KAPI_FN_FB_DISABLED", offsetof(struct NvKmsKapiFunctionsTable, framebufferConsoleDisabled));

    /* KAPI param structs */
    C("NVKMS_ALLOC_DEV_SIZE", sizeof(struct NvKmsKapiAllocateDeviceParams));
    C("NVKMS_ALLOC_DEV_GPU_ID", offsetof(struct NvKmsKapiAllocateDeviceParams, gpuId));
    C("NVKMS_ALLOC_DEV_PRIV", offsetof(struct NvKmsKapiAllocateDeviceParams, privateData));
    C("NVKMS_ALLOC_DEV_CB", offsetof(struct NvKmsKapiAllocateDeviceParams, eventCallback));

    C("NVKMS_DEV_RES_SIZE", sizeof(struct NvKmsKapiDeviceResourcesInfo));
    C("NVKMS_DEV_RES_NUM_HEADS", offsetof(struct NvKmsKapiDeviceResourcesInfo, numHeads));
    C("NVKMS_DEV_RES_NUM_LAYERS", offsetof(struct NvKmsKapiDeviceResourcesInfo, numLayers));
    C("NVKMS_DEV_RES_NUM_CONNS", offsetof(struct NvKmsKapiDeviceResourcesInfo, numConnectors));
    C("NVKMS_DEV_RES_CONNS", offsetof(struct NvKmsKapiDeviceResourcesInfo, connectorHandles));
    C("NVKMS_DEV_RES_SEMSURF_STRIDE", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.semsurf.stride));
    C("NVKMS_DEV_RES_SEMSURF_MAXOFF", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.semsurf.maxSubmittedOffset));
    C("NVKMS_DEV_RES_MIN_W", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.minWidthInPixels));
    C("NVKMS_DEV_RES_MAX_W", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.maxWidthInPixels));
    C("NVKMS_DEV_RES_MIN_H", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.minHeightInPixels));
    C("NVKMS_DEV_RES_MAX_H", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.maxHeightInPixels));
    C("NVKMS_DEV_RES_PITCH_ALIGN", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.pitchAlignment));
    C("NVKMS_DEV_RES_HAS_VIDMEM", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.hasVideoMemory));
    C("NVKMS_DEV_RES_NUM_DISP_SEMS", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.numDisplaySemaphores));
    C("NVKMS_DEV_RES_PAGE_KIND", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.genericPageKind));
    C("NVKMS_DEV_RES_CONTIG_PHYS", offsetof(struct NvKmsKapiDeviceResourcesInfo, caps.contiguousPhysicalMappings));

    C("NVKMS_CONN_INFO_SIZE", sizeof(struct NvKmsKapiConnectorInfo));
    C("NVKMS_CONN_INFO_TYPE", offsetof(struct NvKmsKapiConnectorInfo, type));
    C("NVKMS_STATIC_DPY_SIZE", sizeof(struct NvKmsKapiStaticDisplayInfo));
    C("NVKMS_STATIC_DPY_CONN", offsetof(struct NvKmsKapiStaticDisplayInfo, connectorHandle));
    C("NVKMS_STATIC_DPY_HEADMASK", offsetof(struct NvKmsKapiStaticDisplayInfo, headMask));
    C("NVKMS_DYN_DPY_SIZE", sizeof(struct NvKmsKapiDynamicDisplayParams));
    C("NVKMS_DYN_DPY_HANDLE", offsetof(struct NvKmsKapiDynamicDisplayParams, handle));
    C("NVKMS_DYN_DPY_CONNECTED", offsetof(struct NvKmsKapiDynamicDisplayParams, connected));
    C("NVKMS_DYN_DPY_EDID_SIZE", offsetof(struct NvKmsKapiDynamicDisplayParams, edid.bufferSize));
    C("NVKMS_DYN_DPY_EDID_BUF", offsetof(struct NvKmsKapiDynamicDisplayParams, edid.buffer));

    C("NVKMS_DPY_MODE_SIZE", sizeof(struct NvKmsKapiDisplayMode));
    C("NVKMS_DPY_MODE_REFRESH", offsetof(struct NvKmsKapiDisplayMode, timings.refreshRate));
    C("NVKMS_DPY_MODE_PCLK", offsetof(struct NvKmsKapiDisplayMode, timings.pixelClockHz));
    C("NVKMS_DPY_MODE_HVIS", offsetof(struct NvKmsKapiDisplayMode, timings.hVisible));
    C("NVKMS_DPY_MODE_HSYNC_S", offsetof(struct NvKmsKapiDisplayMode, timings.hSyncStart));
    C("NVKMS_DPY_MODE_HSYNC_E", offsetof(struct NvKmsKapiDisplayMode, timings.hSyncEnd));
    C("NVKMS_DPY_MODE_HTOTAL", offsetof(struct NvKmsKapiDisplayMode, timings.hTotal));
    C("NVKMS_DPY_MODE_HSKEW", offsetof(struct NvKmsKapiDisplayMode, timings.hSkew));
    C("NVKMS_DPY_MODE_VVIS", offsetof(struct NvKmsKapiDisplayMode, timings.vVisible));
    C("NVKMS_DPY_MODE_VSYNC_S", offsetof(struct NvKmsKapiDisplayMode, timings.vSyncStart));
    C("NVKMS_DPY_MODE_VSYNC_E", offsetof(struct NvKmsKapiDisplayMode, timings.vSyncEnd));
    C("NVKMS_DPY_MODE_VTOTAL", offsetof(struct NvKmsKapiDisplayMode, timings.vTotal));
    C("NVKMS_DPY_MODE_FLAGS", offsetof(struct NvKmsKapiDisplayMode, timings.flags));
    C("NVKMS_DPY_MODE_WIDTH_MM", offsetof(struct NvKmsKapiDisplayMode, timings.widthMM));
    C("NVKMS_DPY_MODE_HEIGHT_MM", offsetof(struct NvKmsKapiDisplayMode, timings.heightMM));
    C("NVKMS_DPY_MODE_NAME", offsetof(struct NvKmsKapiDisplayMode, name));

    C("NVKMS_ALLOC_MEM_SIZE", sizeof(struct NvKmsKapiAllocateMemoryParams));
    C("NVKMS_ALLOC_MEM_LAYOUT", offsetof(struct NvKmsKapiAllocateMemoryParams, layout));
    C("NVKMS_ALLOC_MEM_TYPE", offsetof(struct NvKmsKapiAllocateMemoryParams, type));
    C("NVKMS_ALLOC_MEM_BYTES", offsetof(struct NvKmsKapiAllocateMemoryParams, size));
    C("NVKMS_ALLOC_MEM_NO_CACHE", offsetof(struct NvKmsKapiAllocateMemoryParams, noDisplayCaching));
    C("NVKMS_ALLOC_MEM_VIDMEM", offsetof(struct NvKmsKapiAllocateMemoryParams, useVideoMemory));
    C("NVKMS_ALLOC_MEM_COMPR", offsetof(struct NvKmsKapiAllocateMemoryParams, compressible));

    C("NVKMS_CREATE_SURF_SIZE", sizeof(struct NvKmsKapiCreateSurfaceParams));
    C("NVKMS_CREATE_SURF_PLANES", offsetof(struct NvKmsKapiCreateSurfaceParams, planes));
    C("NVKMS_CREATE_SURF_PLANE_STRIDE", sizeof(((struct NvKmsKapiCreateSurfaceParams *)0)->planes[0]));
    C("NVKMS_CREATE_SURF_W", offsetof(struct NvKmsKapiCreateSurfaceParams, width));
    C("NVKMS_CREATE_SURF_H", offsetof(struct NvKmsKapiCreateSurfaceParams, height));
    C("NVKMS_CREATE_SURF_FMT", offsetof(struct NvKmsKapiCreateSurfaceParams, format));
    C("NVKMS_CREATE_SURF_EXPLICIT", offsetof(struct NvKmsKapiCreateSurfaceParams, explicit_layout));
    C("NVKMS_CREATE_SURF_LAYOUT", offsetof(struct NvKmsKapiCreateSurfaceParams, layout));
    C("NVKMS_CREATE_SURF_LOG2Y", offsetof(struct NvKmsKapiCreateSurfaceParams, log2GobsPerBlockY));

    C("NVKMS_REQ_CFG_SIZE", sizeof(struct NvKmsKapiRequestedModeSetConfig));
    C("NVKMS_REQ_CFG_HEADS_MASK", offsetof(struct NvKmsKapiRequestedModeSetConfig, headsMask));
    C("NVKMS_REQ_CFG_HEADS", offsetof(struct NvKmsKapiRequestedModeSetConfig, headRequestedConfig));
    C("NVKMS_HEAD_CFG_SIZE", sizeof(struct NvKmsKapiHeadRequestedConfig));
    C("NVKMS_HEAD_CFG_MODECFG", offsetof(struct NvKmsKapiHeadRequestedConfig, modeSetConfig));
    C("NVKMS_HEAD_CFG_FLAGS", offsetof(struct NvKmsKapiHeadRequestedConfig, flags));
    C("NVKMS_HEAD_MODECFG_NUM_DPY", offsetof(struct NvKmsKapiHeadModeSetConfig, numDisplays));
    C("NVKMS_HEAD_MODECFG_DPYS", offsetof(struct NvKmsKapiHeadModeSetConfig, displays));
    C("NVKMS_HEAD_MODECFG_MODE", offsetof(struct NvKmsKapiHeadModeSetConfig, mode));
    C("NVKMS_HEAD_MODECFG_ACTIVE", offsetof(struct NvKmsKapiHeadModeSetConfig, bActive));
    C("NVKMS_HEAD_MODECFG_OLUT_SCALE", offsetof(struct NvKmsKapiHeadModeSetConfig, olutFpNormScale));
    C("NVKMS_HEAD_MODECFG_COLOR_FMT", offsetof(struct NvKmsKapiHeadModeSetConfig, colorFormat));
    C("NVKMS_HEAD_CFG_LAYERS", offsetof(struct NvKmsKapiHeadRequestedConfig, layerRequestedConfig));
    C("NVKMS_LAYER_CFG_SIZE", sizeof(struct NvKmsKapiLayerRequestedConfig));
    C("NVKMS_LAYER_CFG_SURFACE", offsetof(struct NvKmsKapiLayerRequestedConfig, config.surface));
    C("NVKMS_LAYER_CFG_MIN_PRESENT", offsetof(struct NvKmsKapiLayerRequestedConfig, config.minPresentInterval));
    C("NVKMS_LAYER_CFG_SRCX", offsetof(struct NvKmsKapiLayerRequestedConfig, config.srcX));
    C("NVKMS_LAYER_CFG_SRCY", offsetof(struct NvKmsKapiLayerRequestedConfig, config.srcY));
    C("NVKMS_LAYER_CFG_SRCW", offsetof(struct NvKmsKapiLayerRequestedConfig, config.srcWidth));
    C("NVKMS_LAYER_CFG_SRCH", offsetof(struct NvKmsKapiLayerRequestedConfig, config.srcHeight));
    C("NVKMS_LAYER_CFG_DSTX", offsetof(struct NvKmsKapiLayerRequestedConfig, config.dstX));
    C("NVKMS_LAYER_CFG_DSTY", offsetof(struct NvKmsKapiLayerRequestedConfig, config.dstY));
    C("NVKMS_LAYER_CFG_DSTW", offsetof(struct NvKmsKapiLayerRequestedConfig, config.dstWidth));
    C("NVKMS_LAYER_CFG_DSTH", offsetof(struct NvKmsKapiLayerRequestedConfig, config.dstHeight));
    C("NVKMS_LAYER_CFG_TEARING", offsetof(struct NvKmsKapiLayerRequestedConfig, config.tearing));
    C("NVKMS_LAYER_CFG_CSC", offsetof(struct NvKmsKapiLayerRequestedConfig, config.csc));
    C("NVKMS_LAYER_CFG_FLAGS", offsetof(struct NvKmsKapiLayerRequestedConfig, flags));
    C("NVKMS_REPLY_CFG_SIZE", sizeof(struct NvKmsKapiModeSetReplyConfig));
    C("NVKMS_EVENT_TYPE", offsetof(struct NvKmsKapiEvent, type));
    C("NVKMS_EVENT_PRIV", offsetof(struct NvKmsKapiEvent, privateData));
    C("NVKMS_EVENT_FLIP_HEAD", offsetof(struct NvKmsKapiEvent, u.flipOccurred.head));
    return 0;
}
