//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/Priority.java`：
//! 7 档优先级、id 映射、`getPriority(int)` 钳制、图标键与英文 tooltip 默认文案。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Swing `loadIcon(int)`。

/// 对应 `org.jdownloader.controlling.Priority`（声明顺序一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Priority {
    Highest,
    Higher,
    High,
    Default,
    Low,
    Lower,
    Lowest,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Highest => "HIGHEST",
            Self::Higher => "HIGHER",
            Self::High => "HIGH",
            Self::Default => "DEFAULT",
            Self::Low => "LOW",
            Self::Lower => "LOWER",
            Self::Lowest => "LOWEST",
        }
    }

    /// 对应 `Priority.valueOf(name)`，未知值返回 None（供 `getPriorityEnum` 捕获后回退 DEFAULT）。
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "HIGHEST" => Some(Self::Highest),
            "HIGHER" => Some(Self::Higher),
            "HIGH" => Some(Self::High),
            "DEFAULT" => Some(Self::Default),
            "LOW" => Some(Self::Low),
            "LOWER" => Some(Self::Lower),
            "LOWEST" => Some(Self::Lowest),
            _ => None,
        }
    }

    /// 对应 `getId()`。
    pub fn get_id(self) -> i32 {
        match self {
            Self::Highest => 3,
            Self::Higher => 2,
            Self::High => 1,
            Self::Default => 0,
            Self::Low => -1,
            Self::Lower => -2,
            Self::Lowest => -3,
        }
    }

    /// 对应 `getPriority(int p)`：超出 [-3, 3] 先钳制，再映射。
    pub fn from_id(mut p: i32) -> Self {
        if p > 3 {
            p = 3;
        }
        if p < -3 {
            p = -3;
        }
        match p {
            3 => Self::Highest,
            2 => Self::Higher,
            1 => Self::High,
            -1 => Self::Low,
            -2 => Self::Lower,
            -3 => Self::Lowest,
            _ => Self::Default,
        }
    }

    /// 对应 `getIconKey()`（IconKey 字符串，`prio_0` 为 DEFAULT）。
    pub fn get_icon_key(self) -> &'static str {
        match self {
            Self::Highest => "prio_3",
            Self::Higher => "prio_2",
            Self::High => "prio_1",
            Self::Default => "prio_0",
            Self::Low => "prio_-1",
            Self::Lower => "prio_-2",
            Self::Lowest => "prio_-3",
        }
    }

    /// 对应 `T()`（`_GUI.T.gui_treetable_tooltip_priority*` 英文默认文案）。
    pub fn get_translation(self) -> &'static str {
        match self {
            Self::Highest => "Highest Priority",
            Self::Higher => "Higher Priority",
            Self::High => "High Priority",
            Self::Default => "Default Priority",
            Self::Low => "Low Priority",
            Self::Lower => "Lower Priority",
            Self::Lowest => "Lowest Priority",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_ids_icons_and_clamping_match_upstream() {
        assert_eq!(Priority::Highest.get_id(), 3);
        assert_eq!(Priority::Lowest.get_id(), -3);
        assert_eq!(Priority::Default.get_id(), 0);
        assert_eq!(Priority::from_id(9), Priority::Highest);
        assert_eq!(Priority::from_id(-9), Priority::Lowest);
        assert_eq!(Priority::from_id(0), Priority::Default);
        assert_eq!(Priority::from_id(-1), Priority::Low);
        assert_eq!(Priority::from_name("LOWEST"), Some(Priority::Lowest));
        assert_eq!(Priority::from_name("bogus"), None);
        assert_eq!(Priority::High.get_icon_key(), "prio_1");
        assert_eq!(Priority::Default.get_icon_key(), "prio_0");
        assert_eq!(Priority::Low.get_icon_key(), "prio_-1");
        assert_eq!(Priority::Highest.get_translation(), "Highest Priority");
        assert_eq!(Priority::Lowest.get_translation(), "Lowest Priority");
    }
}
