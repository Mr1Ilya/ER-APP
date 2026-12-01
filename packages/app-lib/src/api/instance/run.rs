use crate::server_address::ServerAddress;
use crate::state::{
    Credentials, InstanceLink, ProcessMetadata, Settings, State,
};
use crate::util::fetch::{self, INSECURE_REQWEST_CLIENT};
use crate::util::io::IOError;
use serde_json::json;
use std::time::Duration;
use tokio::process::Command;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub enum QuickPlayType {
    None,
    Singleplayer(String),
    Server(ServerAddress),
}

#[tracing::instrument]
pub async fn run(
    instance_id: &str,
    quick_play_type: QuickPlayType,
) -> crate::Result<ProcessMetadata> {
    let state = State::get().await?;
    let default_account = Credentials::get_default_credential(&state.pool)
        .await?
        .ok_or_else(|| crate::ErrorKind::NoCredentialsError.as_error())?;

    run_credentials(instance_id, &default_account, quick_play_type).await
}

#[tracing::instrument(skip(credentials))]
async fn run_credentials(
    instance_id: &str,
    credentials: &Credentials,
    quick_play_type: QuickPlayType,
) -> crate::Result<ProcessMetadata> {
    let state = State::get().await?;
    let settings = Settings::get(&state.pool).await?;
    let context =
        crate::state::instances::commands::get_instance_launch_context(
            instance_id,
            &state.pool,
        )
        .await?
        .ok_or_else(|| {
            crate::ErrorKind::OtherError(format!(
                "Tried to run a nonexistent instance {instance_id}!"
            ))
        })?;

    let pre_launch_hooks = context
        .launch_overrides
        .hooks
        .pre_launch
        .as_ref()
        .or(settings.hooks.pre_launch.as_ref())
        .filter(|hook_command| !hook_command.is_empty());
    if let Some(hook) = pre_launch_hooks {
        let mut cmd = shlex::split(hook)
            .ok_or_else(|| {
                crate::ErrorKind::LauncherError(format!(
                    "Invalid pre-launch command: {hook}",
                ))
            })?
            .into_iter();

        if let Some(command) = cmd.next() {
            let full_path = crate::util::io::canonicalize(
                state
                    .directories
                    .instances_dir()
                    .join(&context.instance.path),
            )?;
            let result = Command::new(command)
                .args(cmd)
                .current_dir(&full_path)
                .spawn()
                .map_err(|e| IOError::with_path(e, &full_path))?
                .wait()
                .await
                .map_err(IOError::from)?;

            if !result.success() {
                return Err(crate::ErrorKind::LauncherError(format!(
                    "Non-zero exit code for pre-launch hook: {}",
                    result.code().unwrap_or(-1)
                ))
                .as_error());
            }
        }
    }

    let java_args = context
        .launch_overrides
        .extra_launch_args
        .clone()
        .unwrap_or(settings.extra_launch_args);
    let wrapper = context
        .launch_overrides
        .hooks
        .wrapper
        .clone()
        .or(settings.hooks.wrapper)
        .filter(|hook_command| !hook_command.is_empty());
    let memory = context.launch_overrides.memory.unwrap_or(settings.memory);
    let resolution = context
        .launch_overrides
        .game_resolution
        .unwrap_or(settings.game_resolution);
    let env_args = context
        .launch_overrides
        .custom_env_vars
        .clone()
        .unwrap_or(settings.custom_env_vars);
    let post_exit_hook = context
        .launch_overrides
        .hooks
        .post_exit
        .clone()
        .or(settings.hooks.post_exit)
        .filter(|hook_command| !hook_command.is_empty());

    let mut mc_set_options: Vec<(String, String)> = vec![];
    if let Some(fullscreen) = context.launch_overrides.force_fullscreen {
        mc_set_options.push(("fullscreen".to_string(), fullscreen.to_string()));
    } else if settings.force_fullscreen {
        mc_set_options.push(("fullscreen".to_string(), "true".to_string()));
    }

    if let Some(project_id) = server_play_project_id(&context.link)
        && !project_id.trim().is_empty()
    {
        let server_id = uuid::Uuid::new_v4().to_string();
        let join_result = fetch::INSECURE_REQWEST_CLIENT
			.post("https://sessionserver.mojang.com/session/minecraft/join")
			.json(&json!({
				"accessToken": &credentials.access_token,
				"selectedProfile": credentials.offline_profile.id.simple().to_string(),
				"serverId": &server_id,
			}))
			.timeout(Duration::from_secs(5))
			.send()
			.await;

        match join_result {
            Ok(resp) if resp.status().is_success() => {
                let result = fetch::post_json(
                    concat!(
                        env!("MODRINTH_API_BASE_URL"),
                        "analytics/minecraft-server-play"
                    ),
                    json!({
                        "project_id": project_id,
                        "username": &credentials.offline_profile.name,
                        "server_id": &server_id,
                    }),
                    &state.api_semaphore,
                    &state.pool,
                )
                .await;

                match result {
                    Ok(()) => {
                        info!(
                            "Tracked server play for '{project_id}' in analytics"
                        )
                    }
                    Err(err) => warn!("Failed to report server play: {err:?}"),
                }
            }
            Ok(resp) => warn!(
                "Failed to join Mojang session server: HTTP {}",
                resp.status()
            ),
            Err(err) => warn!("Failed to join Mojang session server: {err:?}"),
        }
    }

    crate::minecraft_skins::flush_pending_skin_change().await?;
    crate::launcher::launch_minecraft(
        &java_args,
        &env_args,
        &mc_set_options,
        &wrapper,
        &memory,
        &resolution,
        credentials,
        post_exit_hook,
        &context,
        quick_play_type,
    )
    .await
}

fn server_play_project_id(link: &InstanceLink) -> Option<&String> {
    match link {
        InstanceLink::ServerProject { project_id }
        | InstanceLink::ServerProjectModpack {
            server_project_id: project_id,
            ..
        } => Some(project_id),
        InstanceLink::Unmanaged
        | InstanceLink::ModrinthModpack { .. }
        | InstanceLink::ModrinthHosting { .. }
        | InstanceLink::ImportedModpack { .. }
        | InstanceLink::SharedInstance { .. } => None,
    }
}

pub async fn kill(instance_id: &str) -> crate::Result<()> {
    let state = State::get().await?;
    let processes =
        crate::api::process::get_by_instance_id(instance_id).await?;

    for process in processes {
        state.process_manager.kill(process.uuid).await?;
    }

    Ok(())
}

async fn resolve_endrage_credentials(
    pool: &sqlx::SqlitePool,
) -> crate::Result<Option<(String, String)>> {
    let is_endrage = |c: &Credentials| {
        c.refresh_token == "endrage" || c.access_token.starts_with("endrage:")
    };

    if let Some(active) = Credentials::get_active(pool).await?
        && is_endrage(&active)
    {
        let token = active
            .access_token
            .strip_prefix("endrage:")
            .unwrap_or(&active.access_token)
            .to_string();
        if !token.is_empty() {
            return Ok(Some((active.offline_profile.id.to_string(), token)));
        }
    }

    let all = Credentials::get_all(pool).await?;
    for (_, cred) in all {
        if is_endrage(&cred) {
            let token = cred
                .access_token
                .strip_prefix("endrage:")
                .unwrap_or(&cred.access_token)
                .to_string();
            if !token.is_empty() {
                return Ok(Some((cred.offline_profile.id.to_string(), token)));
            }
        }
    }

    Ok(None)
}

async fn send_endrage_playtime(
    token: &str,
    seconds: u64,
    game_version: &str,
    loader: &str,
    instance_name: &str,
    session_id: String,
) -> crate::Result<()> {
    let payload = json!({
        "seconds": seconds,
        "game_version": game_version,
        "loader": loader,
        "instance_name": instance_name,
        "session_id": session_id,
    });

    let resp = INSECURE_REQWEST_CLIENT
        .post("https://api.end-rage.ru/api/analytics/playtime")
        .header("Authorization", format!("Bearer {token}"))
        .json(&payload)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(crate::ErrorKind::OtherError(format!(
            "EndRage playtime analytics returned {status}: {text}"
        ))
        .into());
    }

    Ok(())
}

#[tracing::instrument]
pub async fn try_update_playtime_by_instance_id(
    instance_id: &str,
) -> crate::Result<()> {
    let state = State::get().await?;
    let context =
        crate::state::instances::commands::get_instance_launch_context(
            instance_id,
            &state.pool,
        )
        .await?
        .ok_or_else(|| {
            crate::ErrorKind::OtherError(format!(
                "Tried to update playtime for nonexistent instance {instance_id}!"
            ))
        })?;

    let Some((user_uuid, token)) =
        resolve_endrage_credentials(&state.pool).await?
    else {
        return Ok(());
    };

    let game_version = &context.applied_content_set.game_version;
    let loader = context.applied_content_set.loader.as_str();
    let instance_name = &context.instance.name;

    if context.instance.submitted_time_played > 0 {
        let sync_dir = state.directories.caches_dir().join("endrage_playtime_sync");
        let safe_id: String = context
            .instance
            .id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let marker_path = sync_dir.join(format!("{user_uuid}_{safe_id}.done"));
        if !tokio::fs::try_exists(&marker_path).await.unwrap_or(false) {
            let legacy_session_id = format!("legacy-{}-{}", user_uuid, context.instance.id);
            if send_endrage_playtime(
                &token,
                context.instance.submitted_time_played,
                game_version,
                loader,
                instance_name,
                legacy_session_id,
            )
            .await
            .is_ok()
            {
                let _ = tokio::fs::create_dir_all(&sync_dir).await;
                let _ = tokio::fs::write(&marker_path, b"1").await;
            }
        }
    }

    let updated_recent_playtime = context.instance.recent_time_played;
    if updated_recent_playtime > 0 {
        send_endrage_playtime(
            &token,
            updated_recent_playtime,
            game_version,
            loader,
            instance_name,
            uuid::Uuid::new_v4().to_string(),
        )
        .await?;

        crate::state::instances::commands::mark_instance_playtime_submitted(
            &context.instance.id,
            updated_recent_playtime,
            &state.pool,
        )
        .await?;
    }

    Ok(())
}
