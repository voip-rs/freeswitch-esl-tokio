//! Builders for `conference` API sub-commands (mute, hold, DTMF).

use std::fmt;

use crate::commands::argument::{
    check_field, survives_api_line, CommandArgumentError, CommandField, Position,
};

wire_enum! {
    /// Conference member mute/unmute action.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MuteAction {
        /// Mute the member's audio.
        Mute => "mute",
        /// Unmute the member's audio.
        Unmute => "unmute",
    }
    error ParseMuteActionError("mute action");
    tests: mute_action_tests;
}

/// Refuse a conference name the switch would not read back as itself: it opens the command's
/// line, which the switch strips and splits on blanks.
fn check_conference(name: &str) -> Result<(), CommandArgumentError> {
    check_field(
        CommandField::Conference,
        name,
        survives_api_line(name, Position::Opens),
    )
}

/// Mute or unmute a conference member: `conference <name> mute|unmute <member>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConferenceMute {
    name: String,
    action: MuteAction,
    member: String,
}

impl ConferenceMute {
    /// Create a new conference mute/unmute command, refusing a conference name the switch's
    /// split of its line would not read back as itself.
    pub fn new(
        name: impl Into<String>,
        action: MuteAction,
        member: impl Into<String>,
    ) -> Result<Self, CommandArgumentError> {
        let name = name.into();
        check_conference(&name)?;
        Ok(Self {
            name,
            action,
            member: member.into(),
        })
    }

    /// Conference room name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Mute or unmute.
    pub fn action(&self) -> MuteAction {
        self.action
    }

    /// Member ID, or `"all"` for all members.
    pub fn member(&self) -> &str {
        &self.member
    }
}

impl fmt::Display for ConferenceMute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "conference {} {} {}",
            self.name, self.action, self.member
        )
    }
}

wire_enum! {
    /// Conference member hold/unhold action.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum HoldAction {
        /// Place the member on hold with music-on-hold.
        Hold => "hold",
        /// Return the member to the conference.
        Unhold => "unhold",
    }
    error ParseHoldActionError("hold action");
    tests: hold_action_tests;
}

/// Hold or unhold a conference member: `conference <name> hold|unhold <member> [stream]`.
///
/// `Hold` plays music-on-hold to the member; `Unhold` returns them to the conference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConferenceHold {
    name: String,
    action: HoldAction,
    member: String,
    stream: Option<String>,
}

impl ConferenceHold {
    /// Create a new conference hold/unhold command, refusing a conference name the switch's
    /// split of its line would not read back as itself.
    pub fn new(
        name: impl Into<String>,
        action: HoldAction,
        member: impl Into<String>,
    ) -> Result<Self, CommandArgumentError> {
        let name = name.into();
        check_conference(&name)?;
        Ok(Self {
            name,
            action,
            member: member.into(),
            stream: None,
        })
    }

    /// Set the MOH stream URI for hold, refusing one the switch's split of its line would not
    /// read back as itself.
    pub fn with_stream(mut self, stream: impl Into<String>) -> Result<Self, CommandArgumentError> {
        let stream = stream.into();
        check_field(
            CommandField::Stream,
            &stream,
            survives_api_line(&stream, Position::Closes),
        )?;
        self.stream = Some(stream);
        Ok(self)
    }

    /// Conference room name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Hold or unhold.
    pub fn action(&self) -> HoldAction {
        self.action
    }

    /// Member ID, or `"all"` for all members.
    pub fn member(&self) -> &str {
        &self.member
    }

    /// MOH stream URI (e.g. `local_stream://moh`). Only meaningful with [`HoldAction::Hold`].
    pub fn stream(&self) -> Option<&str> {
        self.stream
            .as_deref()
    }
}

impl fmt::Display for ConferenceHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "conference {} {} {}",
            self.name, self.action, self.member
        )?;
        if let Some(ref stream) = self.stream {
            write!(f, " {}", stream)?;
        }
        Ok(())
    }
}

/// Send DTMF to conference members: `conference <name> dtmf <member> <digits>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConferenceDtmf {
    name: String,
    member: String,
    dtmf: String,
}

impl ConferenceDtmf {
    /// Create a new conference DTMF command, refusing a conference name the switch's split of
    /// its line would not read back as itself.
    pub fn new(
        name: impl Into<String>,
        member: impl Into<String>,
        dtmf: impl Into<String>,
    ) -> Result<Self, CommandArgumentError> {
        let name = name.into();
        check_conference(&name)?;
        Ok(Self {
            name,
            member: member.into(),
            dtmf: dtmf.into(),
        })
    }

    /// Conference room name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Member ID, or `"all"`.
    pub fn member(&self) -> &str {
        &self.member
    }

    /// DTMF digit string (e.g. `"1234#"`).
    pub fn dtmf(&self) -> &str {
        &self.dtmf
    }
}

impl fmt::Display for ConferenceDtmf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "conference {} dtmf {} {}",
            self.name, self.member, self.dtmf
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conference_mute_renders_both_actions() {
        for (action, wire) in [
            (MuteAction::Mute, "conference conf1 mute 5"),
            (MuteAction::Unmute, "conference conf1 unmute 5"),
        ] {
            assert_eq!(
                ConferenceMute::new("conf1", action, "5")
                    .unwrap()
                    .to_string(),
                wire
            );
        }
    }

    #[test]
    fn conference_hold_renders_both_actions_and_the_stream() {
        assert_eq!(
            ConferenceHold::new("conf1", HoldAction::Hold, "all")
                .unwrap()
                .to_string(),
            "conference conf1 hold all"
        );
        assert_eq!(
            ConferenceHold::new("conf1", HoldAction::Unhold, "all")
                .unwrap()
                .to_string(),
            "conference conf1 unhold all"
        );
        assert_eq!(
            ConferenceHold::new("conf1", HoldAction::Hold, "all")
                .unwrap()
                .with_stream("local_stream://moh")
                .unwrap()
                .to_string(),
            "conference conf1 hold all local_stream://moh"
        );
    }

    #[test]
    fn conference_dtmf_renders() {
        assert_eq!(
            ConferenceDtmf::new("conf1", "all", "1234")
                .unwrap()
                .to_string(),
            "conference conf1 dtmf all 1234"
        );
    }
}
