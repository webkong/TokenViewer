#ifndef TokenViewer_Bridging_Header_h
#define TokenViewer_Bridging_Header_h

#include <stdint.h>

typedef struct CoreHandle CoreHandle;
typedef struct ScanHandle ScanHandle;

ScanHandle* _Nullable tt_scan_open(const CoreHandle* _Nullable handle);
char* _Nullable tt_scan_usage(ScanHandle* _Nonnull handle, int32_t rebuild);
char* _Nullable tt_scan_sessions(ScanHandle* _Nonnull handle);
void tt_scan_close(ScanHandle* _Nonnull handle);

CoreHandle* _Nullable tt_init(const char* _Nonnull db_path);
char* _Nullable tt_read_snapshot(const char* _Nonnull path, const char* _Nonnull json);
char* _Nullable tt_agent_metadata(CoreHandle* _Nullable handle);
char* _Nullable tt_sync_all(CoreHandle* _Nullable handle);
char* _Nullable tt_get_codex_homes(CoreHandle* _Nullable handle, int32_t force);
char* _Nullable tt_set_codex_additional_homes(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_set_pricing(const char* _Nonnull json);
char* _Nullable tt_rebuild_all(CoreHandle* _Nullable handle);
char* _Nullable tt_get_agent_status(CoreHandle* _Nullable handle);
char* _Nullable tt_get_provider_status(CoreHandle* _Nullable handle);
char* _Nullable tt_query_summary(CoreHandle* _Nullable handle, const char* _Nonnull from, const char* _Nonnull to);
char* _Nullable tt_query_daily(CoreHandle* _Nullable handle, const char* _Nonnull from, const char* _Nonnull to);
char* _Nullable tt_query_hourly(CoreHandle* _Nullable handle, const char* _Nonnull from, const char* _Nonnull to);
char* _Nullable tt_query_agent_trend(CoreHandle* _Nullable handle, const char* _Nonnull from, const char* _Nonnull to, const char* _Nonnull source, int32_t hourly);
char* _Nullable tt_query_model_breakdown(CoreHandle* _Nullable handle, const char* _Nonnull from, const char* _Nonnull to);
char* _Nullable tt_query_project_usage(CoreHandle* _Nullable handle);
char* _Nullable tt_query_heatmap(CoreHandle* _Nullable handle, int32_t weeks);
void tt_free_string(char* _Nullable ptr);
void tt_destroy(CoreHandle* _Nullable handle);

char* _Nullable tt_skills_list(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_list_for_agents(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_list_agents(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_organize(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_delete(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_install(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_restore(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_link(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_unlink(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_git_status(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_git_sync(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_git_pull(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_git_force_pull(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_git_push(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_git_force_push(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_git_push_filtered(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_git_force_push_filtered(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_git_connectivity(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_add_custom_agent(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_remove_custom_agent(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_get_config(CoreHandle* _Nullable handle);
char* _Nullable tt_skills_set_git_config(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_skills_detect_installed(CoreHandle* _Nullable handle);

char* _Nullable tt_sessions_scan(CoreHandle* _Nullable handle);
char* _Nullable tt_sessions_list(CoreHandle* _Nullable handle, const char* _Nonnull source, int32_t offset, int32_t limit);
char* _Nullable tt_sessions_count(CoreHandle* _Nullable handle, const char* _Nonnull source);
char* _Nullable tt_sessions_sources(CoreHandle* _Nullable handle);
char* _Nullable tt_sessions_rename(CoreHandle* _Nullable handle, const char* _Nonnull session_id, const char* _Nonnull title);

char* _Nullable tt_device_sync_get_config(CoreHandle* _Nullable handle);
char* _Nullable tt_device_sync_set_config(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_set_provider_credentials(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_clear_provider_credentials(CoreHandle* _Nullable handle);
char* _Nullable tt_device_sync_test_connection(CoreHandle* _Nullable handle);
char* _Nullable tt_device_sync_create_vault(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_join_vault(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_set_master_key(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_preview_push(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_push(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_preview_pull(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_prepare_apply(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_commit_apply(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_rollback_apply(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_finalize_apply(CoreHandle* _Nullable handle, const char* _Nonnull json);
char* _Nullable tt_device_sync_recover_pending_apply(CoreHandle* _Nullable handle);
char* _Nullable tt_device_sync_list_snapshots(CoreHandle* _Nullable handle);
char* _Nullable tt_device_sync_get_status(CoreHandle* _Nullable handle);

#endif
