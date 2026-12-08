/* ACT4 requires this header separately from rvmodel_macros.h.
 *
 * The privileged / Sv39 selection declares S-mode and Sv39 translation with
 * zero PMP entries, matching the ruscv-sim profile. Non-privileged selections
 * keep rvtest_config.h / rvtest_config_fd.h unchanged.
 */
#define RVMODEL_PMP_GRAIN 0
#define RVMODEL_NUM_PMPS 0
#define S_SUPPORTED
#define SV39_SUPPORTED
