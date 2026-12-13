use std::sync::Arc;

use futures::future::BoxFuture;
use tbot::{contexts::Command, types::parameters, Bot};
use tokio::sync::{Mutex, Notify};

use crate::data::Database;

mod export;
mod rss;
mod start;
mod sub;
mod unsub;

macro_rules! add_handlers {
    (
        $event_loop:ident,
        $opt:ident,
        $env:ident,
        $persist:ident,
        $operation_lock:ident,
        $activity:ident,
        [$($cmd:ident),*]
    ) => {
        $({
            let env = $env.clone();
            let opt = $opt.clone();
            let persist = $persist.clone();
            let operation_lock = $operation_lock.clone();
            let activity = $activity.clone();
            let h = move |cmd: Arc<Command>| {
                let env = env.clone();
                let opt = opt.clone();
                let persist = persist.clone();
                let operation_lock = operation_lock.clone();
                let activity = activity.clone();
                async move {
                    let _guard = operation_lock.lock().await;
                    let bot = cmd.bot.clone();
                    let chat_id = cmd.chat.id;
                    if check_command(&opt, &cmd).await {
                        if let Err(error) = self::$cmd::$cmd(env, cmd, persist).await {
                            crate::print_error(error);
                            if let Err(error) = bot
                                .send_message(
                                    chat_id,
                                    parameters::Text::with_plain(tr!("request_failed")),
                                )
                                .call()
                                .await
                            {
                                crate::print_error(error);
                            }
                        }
                    }
                    activity.complete().await;
                }
            };
            $event_loop.command(stringify!($cmd), h);
        })*
    };
}

pub type CommandPersister =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

#[derive(Default)]
pub struct CommandActivity {
    completed: Mutex<u64>,
    notify: Notify,
}

impl CommandActivity {
    pub async fn completed(&self) -> u64 {
        *self.completed.lock().await
    }

    async fn complete(&self) {
        let mut completed = self.completed.lock().await;
        *completed += 1;
        self.notify.notify_one();
    }

    pub async fn wait_after(&self, sequence: u64) {
        loop {
            let notified = self.notify.notified();
            if self.completed().await > sequence {
                return;
            }
            notified.await;
        }
    }
}

pub fn register_commands_with_persistence(
    event_loop: &mut tbot::EventLoop,
    opt: Arc<crate::Opt>,
    db: Arc<Mutex<Database>>,
    persist: CommandPersister,
    operation_lock: Arc<Mutex<()>>,
    activity: Arc<CommandActivity>,
) {
    add_handlers!(
        event_loop,
        opt,
        db,
        persist,
        operation_lock,
        activity,
        [start, rss, sub, unsub, export]
    );
}

pub async fn check_command(opt: &crate::Opt, cmd: &Command) -> bool {
    use tbot::types::chat::Kind::*;
    let reply_target = &mut MsgTarget::new(cmd.chat.id, cmd.message_id);

    // Private mode
    if !opt.admin.is_empty() && !is_from_bot_admin(cmd, &opt.admin) {
        eprintln!(
            "Unauthenticated request from user/channel: {:?}, command: {}, args: {}",
            cmd.from, cmd.command, cmd.text.value
        );
        return false;
    }

    match cmd.chat.kind {
        Channel { .. } => {
            let msg = tr!("commands_in_private_channel");
            let _ignore_result =
                update_response(&cmd.bot, reply_target, parameters::Text::with_plain(msg)).await;
            return false;
        }
        // Restrict mode: bot commands are only accessible to admins.
        Group { .. } | Supergroup { .. } if opt.restricted => {
            let user_is_admin = is_from_chat_admin(cmd).await;
            if !user_is_admin {
                let _ignore_result = update_response(
                    &cmd.bot,
                    reply_target,
                    parameters::Text::with_plain(tr!("group_admin_only_command")),
                )
                .await;
            }
            return user_is_admin;
        }
        _ => (),
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn command_activity_waits_for_a_new_completion() {
        let activity = Arc::new(CommandActivity::default());
        activity.complete().await;
        let sequence = activity.completed().await;

        let waiter_activity = activity.clone();
        let mut waiter = tokio::spawn(async move {
            waiter_activity.wait_after(sequence).await;
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiter)
                .await
                .is_err()
        );
        activity.complete().await;

        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
    }
}

fn is_from_bot_admin(cmd: &Command, admins: &[i64]) -> bool {
    use tbot::types::message::From;
    match &cmd.from {
        Some(from) => {
            let id = match from {
                From::User(user) => user.id.0,
                From::Chat(chat) => chat.id.0,
            };
            admins.contains(&id)
        }
        None => false,
    }
}

async fn is_from_chat_admin(cmd: &Command) -> bool {
    use tbot::types::message::From;
    match &cmd.from {
        Some(From::User(user)) => {
            let admins = match cmd.bot.get_chat_administrators(cmd.chat.id).call().await {
                Ok(r) => r,
                _ => return false,
            };
            admins.iter().any(|member| member.user.id == user.id)
        }
        Some(From::Chat(chat)) => chat.id == cmd.chat.id,
        None => false,
    }
}

#[derive(Debug, Copy, Clone)]
struct MsgTarget {
    chat_id: tbot::types::chat::Id,
    message_id: tbot::types::message::Id,
    first_time: bool,
}

impl MsgTarget {
    fn new(chat_id: tbot::types::chat::Id, message_id: tbot::types::message::Id) -> Self {
        MsgTarget {
            chat_id,
            message_id,
            first_time: true,
        }
    }
    fn update(&mut self, message_id: tbot::types::message::Id) {
        self.message_id = message_id;
        self.first_time = false;
    }
}

async fn update_response(
    bot: &Bot,
    target: &mut MsgTarget,
    message: parameters::Text,
) -> Result<(), tbot::errors::MethodCall> {
    let msg = if target.first_time {
        bot.send_message(target.chat_id, message)
            .in_reply_to(target.message_id)
            .is_web_page_preview_disabled(true)
            .call()
            .await?
    } else {
        bot.edit_message_text(target.chat_id, target.message_id, message)
            .is_web_page_preview_disabled(true)
            .call()
            .await?
    };
    target.update(msg.id);
    Ok(())
}

async fn check_channel_permission(
    cmd: &Command,
    channel: &str,
    target: &mut MsgTarget,
) -> Result<Option<tbot::types::chat::Id>, tbot::errors::MethodCall> {
    use tbot::errors::MethodCall;
    let bot = &cmd.bot;
    let from = cmd
        .from
        .as_ref()
        .expect("UNREACHABLE: message from channel");

    if from.is_chat() {
        // FIXME: error message
        return Ok(None);
    }

    let user_id = from.clone().expect_user().id;

    let channel_id = channel
        .parse::<i64>()
        .map(|id| parameters::ChatId::Id(id.into()))
        .unwrap_or_else(|_| parameters::ChatId::Username(channel.to_string()));

    update_response(
        bot,
        target,
        parameters::Text::with_plain(tr!("verifying_channel")),
    )
    .await?;

    let chat = match bot.get_chat(channel_id.clone()).call().await {
        Err(MethodCall::RequestError {
            description,
            error_code: 400,
            ..
        }) => {
            let msg = tr!("unable_to_find_target_channel", desc = description);
            update_response(bot, target, parameters::Text::with_plain(&msg)).await?;
            return Ok(None);
        }
        other => other?,
    };
    if !chat.kind.is_channel() {
        update_response(
            bot,
            target,
            parameters::Text::with_plain(tr!("target_must_be_a_channel")),
        )
        .await?;
        return Ok(None);
    }
    let admins = match bot.get_chat_administrators(channel_id).call().await {
        Err(MethodCall::RequestError {
            description,
            error_code: 400,
            ..
        }) => {
            let msg = tr!("unable_to_get_channel_info", desc = description);
            update_response(bot, target, parameters::Text::with_plain(&msg)).await?;
            return Ok(None);
        }
        other => other?,
    };
    let user_is_admin = admins.iter().any(|member| member.user.id == user_id);
    if !user_is_admin {
        update_response(
            bot,
            target,
            parameters::Text::with_plain(tr!("channel_admin_only_command")),
        )
        .await?;
        return Ok(None);
    }
    let bot_is_admin = admins
        .iter()
        .any(|member| member.user.id == *crate::BOT_ID.get().unwrap());
    if !bot_is_admin {
        update_response(
            bot,
            target,
            parameters::Text::with_plain(tr!("make_bot_admin")),
        )
        .await?;
        return Ok(None);
    }
    Ok(Some(chat.id))
}
