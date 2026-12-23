//! Picks the few values we need out of iRacing's session text.
//!
//! It looks like YAML, but names in it aren't always escaped, so strict parsers reject it.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub sub_session_id: i64,
    pub team_racing: bool,
    pub user_id: i64,
    pub team_id: i64,
    /// Whoever iRacing lists in this user's car. In a team race that can be a teammate.
    pub driver_id: i64,
    pub driver_name: String,
}

impl Session {
    /// `None` until the text lists this user's car.
    pub fn parse(text: &str) -> Option<Self> {
        let mut session = Self::default();
        let mut section = "";
        let mut car_idx = None;
        let mut in_own_car = false;
        let mut found = false;
        for line in text.lines() {
            if !line.starts_with([' ', '-']) {
                section = line.trim_end().trim_end_matches(':');
                continue;
            }
            let entry = line.trim_start();
            let entry = entry.strip_prefix("- ").unwrap_or(entry);
            let Some((name, value)) = entry.split_once(':') else {
                continue;
            };
            let value = value.trim();
            let number = || value.parse::<i64>().unwrap_or_default();
            match (section, name) {
                ("WeekendInfo", "SubSessionID") => session.sub_session_id = number(),
                ("WeekendInfo", "TeamRacing") => session.team_racing = number() != 0,
                ("DriverInfo", "DriverCarIdx") => car_idx = Some(number()),
                ("DriverInfo", "DriverUserID") => session.user_id = number(),
                ("DriverInfo", "CarIdx") => {
                    in_own_car = car_idx == Some(number());
                    found |= in_own_car;
                }
                ("DriverInfo", "UserName") if in_own_car => {
                    session.driver_name = value.trim_matches('"').into();
                }
                ("DriverInfo", "UserID") if in_own_car => session.driver_id = number(),
                ("DriverInfo", "TeamID") if in_own_car => session.team_id = number(),
                _ => {}
            }
        }
        found.then_some(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_users_own_car() {
        let text = [
            "---",
            "WeekendInfo:",
            " TrackName: spa up",
            " SubSessionID: 777",
            " TeamRacing: 1",
            " WeekendOptions:",
            "  NumStarters: 40",
            "",
            "SessionInfo:",
            " Sessions:",
            " - SessionNum: 0",
            "",
            "DriverInfo:",
            " DriverCarIdx: 7",
            " DriverUserID: 42",
            " Drivers:",
            " - CarIdx: 6",
            "   UserName: Rival",
            "   UserID: 1",
            "   TeamID: 11",
            " - CarIdx: 7",
            "   UserName: Zoë: O'Neil",
            "   UserID: 42",
            "   TeamID: 99",
            " - CarIdx: 8",
            "   UserName: Other",
            "   UserID: 2",
            "   TeamID: 12",
            "...",
        ]
        .join("\n");
        let expected = Session {
            sub_session_id: 777,
            team_racing: true,
            user_id: 42,
            team_id: 99,
            driver_id: 42,
            driver_name: "Zoë: O'Neil".into(),
        };
        assert_eq!(Session::parse(&text), Some(expected));
        assert_eq!(Session::parse("WeekendInfo:\n SubSessionID: 1\n"), None);
    }
}
