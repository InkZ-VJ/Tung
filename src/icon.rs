//! Lucide icons (ISC licence, see assets/icons/LICENSE).

use iced::widget::svg::{self, Svg};
use iced::{Color, Theme};

macro_rules! icons {
    ($($name:ident => $file:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Icon { $($name),* }

        impl Icon {
            fn bytes(self) -> &'static [u8] {
                match self {
                    $(Icon::$name => include_bytes!(concat!("../assets/icons/", $file, ".svg"))),*
                }
            }
        }
    };
}

icons! {
    Folder => "folder", File => "file", Text => "file-text", Image => "image", Film => "film",
    Archive => "file-archive", Music => "music", Upload => "upload", FolderUp => "folder-up",
    Download => "download", Trash => "trash-2", Copy => "copy", External => "external-link",
    Search => "search", Refresh => "refresh-cw", Plus => "plus", Close => "x",
    Chevron => "chevron-right", Key => "key-round", Settings => "settings-2",
    Import => "file-input", Link => "link", Eye => "eye", Share => "share",
    User => "circle-user", Up => "arrow-up", Down => "arrow-down",
}

impl Icon {
    pub fn for_type(content_type: &str) -> Self {
        let (kind, sub) = content_type.split_once('/').unwrap_or((content_type, ""));
        match kind {
            "image" => Icon::Image,
            "video" => Icon::Film,
            "audio" => Icon::Music,
            "text" => Icon::Text,
            _ if ["json", "yaml", "xml", "pdf"]
                .iter()
                .any(|s| sub.contains(s)) =>
            {
                Icon::Text
            }
            _ if ["zip", "tar", "compressed"].iter().any(|s| sub.contains(s)) => Icon::Archive,
            _ => Icon::File,
        }
    }
}

pub fn icon<'a>(icon: Icon, size: f32, color: impl Fn(&Theme) -> Color + 'a) -> Svg<'a> {
    iced::widget::svg(svg::Handle::from_memory(icon.bytes()))
        .width(size)
        .height(size)
        .style(move |theme, _| svg::Style {
            color: Some(color(theme)),
        })
}
