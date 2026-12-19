use iced::Task;

use super::{Message, LanoriApp, dialog::Kind};

pub(super) struct KickPrompt {
    pub room_id: String,
    pub member_id: String,
    pub name: String,
    pub pending: bool,
    pub error: Option<&'static str>,
}

impl LanoriApp {
    pub(super) fn open_kick(&mut self, room_id: String, member_id: String) -> Task<Message> {
        if self.dialog.is_some() || self.room_snap.state_name != "host-ok"
            || self.room_snap.lifecycle_id.as_deref() != Some(&room_id)
        {
            return Task::none();
        }
        let Some(roster) = self.room_snap.roster.as_ref() else { return Task::none() };
        let Some(member) = roster.members.iter()
            .find(|member| member.id == member_id && roster.host_id() != Some(member.id.as_str()))
        else {
            return Task::none();
        };
        self.kick_prompt = Some(KickPrompt {
            room_id,
            member_id,
            name: member.name.clone(),
            pending: false,
            error: None,
        });
        self.open_dialog(Kind::Kick)
    }

    pub(super) fn confirm_kick(&mut self) -> Task<Message> {
        if !self.dialog.as_ref().is_some_and(|dialog| dialog.kind == Kind::Kick) {
            return Task::none();
        }
        let Some(prompt) = self.kick_prompt.as_mut().filter(|prompt| !prompt.pending) else {
            return Task::none();
        };
        prompt.pending = true;
        prompt.error = None;
        let room = prompt.room_id.clone();
        let member = prompt.member_id.clone();
        Task::perform(async move {
            let expected = room.clone();
            let player = member.clone();
            let result = tokio::task::spawn_blocking(move || crate::controller::kick_room_member(&expected, &player))
                .await
                .unwrap_or(Err("踢出操作中断"));
            (room, member, result)
        }, |(room, member, result)| Message::MemberActionDone { room, member, result })
    }
}
