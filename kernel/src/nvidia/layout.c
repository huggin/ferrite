/*
 * Struct layout probe, compiled and run on the build host by build.rs.
 * It prints Rust constants (sizes and field offsets of NVIDIA's OS-layer
 * structs) so kernel/src/nvidia matches nv.h exactly instead of copying
 * a 900-byte struct by hand. Same x86-64 SysV ABI as the kernel target.
 */
#include <stdio.h>
#include <stddef.h>
#include "nv.h"
#include "nv-ioctl.h"
#include "nv-ioctl-numa.h"

#define C(name, v) printf("pub const %s: usize = %zu;\n", name, (size_t)(v))

int main(void)
{
    C("NV_STATE_SIZE", sizeof(nv_state_t));
    C("NV_STATE_OS_STATE", offsetof(nv_state_t, os_state));
    C("NV_STATE_FLAGS", offsetof(nv_state_t, flags));
    C("NV_STATE_GPU_ID", offsetof(nv_state_t, gpu_id));
    C("NV_STATE_CPU_NUMA_NODE_ID", offsetof(nv_state_t, cpu_numa_node_id));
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
    C("CARD_INFO_SIZE", sizeof(nv_ioctl_card_info_t));
    C("RM_API_VERSION_SIZE", sizeof(nv_ioctl_rm_api_version_t));
    C("XFER_SIZE", sizeof(nv_ioctl_xfer_t));
    C("QUERY_DEVICE_INTR_SIZE", sizeof(nv_ioctl_query_device_intr_t));
    C("SYS_PARAMS_SIZE", sizeof(nv_ioctl_sys_params_t));
    C("EXPORT_TO_DMABUF_FD_SIZE", sizeof(nv_ioctl_export_to_dma_buf_fd_t));
    C("WAIT_OPEN_COMPLETE_SIZE", sizeof(nv_ioctl_wait_open_complete_t));
    C("NUMA_INFO_SIZE", sizeof(nv_ioctl_numa_info_t));
    C("SET_NUMA_STATUS_SIZE", sizeof(nv_ioctl_set_numa_status_t));
    C("ABSOLUTE_MAX_IOCTL_SIZE", NV_ABSOLUTE_MAX_IOCTL_SIZE);
    C("MAPPING_NODE_PRANGES", offsetof(nv_alloc_mapping_list_node_t, context.memArea.pRanges));
    C("MAPPING_NODE_NEXT", offsetof(nv_alloc_mapping_list_node_t, pNext));
    return 0;
}
