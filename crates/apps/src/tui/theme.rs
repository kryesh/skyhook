//! Colours: neutral UI surfaces, a semantic content palette, and the code palette.
//!
//! A product installs its look once at startup; `Palette::DEFAULT` is Skyhook's
//! blue/cyan palette (OKLCH converted to sRGB, chroma reduced at fixed hue and
//! lightness until in gamut) and `SyntaxPalette::DEFAULT` colours code the same way
//! in every product. A terminal that says it does not keep 24-bit colour is drawn in
//! `Theme::SIMPLE` whatever the product.
use super::colors::Colors;
pub use ratatui::style::Color;
use std::sync::OnceLock;
use syntect::highlighting::{
    Color as SyntaxColor, StyleModifier, Theme as SyntaxTheme, ThemeItem, ThemeSettings,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub ui: Palette,
    pub syntax: SyntaxPalette,
}

impl Theme {
    /// The terminal's own colours on its own background, so the look follows the
    /// person's terminal theme, light or dark. Every surface is the default background
    /// and text the default foreground. Only red, green, yellow, magenta and cyan are
    /// named: black and white vanish on one kind of theme, blue is unreadable on the
    /// stock dark ones, and themes repurpose the bright eight. Bright black is the one
    /// grey: it reaches the terminal as dim text or reverse video, never as that colour.
    pub(super) const SIMPLE: Self = Self {
        ui: Palette {
            base: Color::Reset,
            panel: Color::Reset,
            input: Color::Reset,
            agent: Color::Reset,
            user: Color::Reset,
            selected: Color::DarkGray,
            code_bg: Color::Reset,
            edge: Some(Color::DarkGray),
            fg: Color::Reset,
            muted: Color::DarkGray,
            emphasis: Color::Cyan,
            strong: Color::Magenta,
            accent: Color::Cyan,
            success: Color::Green,
            warning: Color::Yellow,
            caution: Color::Red,
            error: Color::Red,
        },
        syntax: SyntaxPalette {
            text: Color::Reset,
            comment: Color::DarkGray,
            keyword: Color::Magenta,
            literal: Color::Cyan,
            number: Color::Cyan,
            string: Color::Green,
            label: Color::Cyan,
            regexp: Color::Yellow,
            operator: Color::Red,
            heading: Color::Cyan,
        },
    };
}

/// How the terminal presents a product beside its definition.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub theme: Theme,
    /// Shown in an empty conversation before the first message.
    pub placeholder: &'static str,
}

impl Look {
    pub const SKYHOOK: Self = Self {
        theme: Theme {
            ui: Palette::DEFAULT,
            syntax: SyntaxPalette::DEFAULT,
        },
        placeholder: "Start a conversation, or /sessions to open one.",
    };
}

/// Semantic UI colours. Text colours keep WCAG contrast of at least 4.5:1 on
/// `user` and 3:1 on `selected`; `emphasis` and `error` must stay distinguishable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub base: Color,
    pub panel: Color,
    pub input: Color,
    pub agent: Color,
    pub user: Color,
    pub selected: Color,
    /// Markdown code-block surface; syntax spans and tool output stay foreground-only.
    pub code_bg: Color,
    /// Lines that mark the input surface off where its background does not.
    pub edge: Option<Color>,
    pub fg: Color,
    pub muted: Color,
    /// Headings, inline code, markers, the selected tab, in-flight status.
    pub emphasis: Color,
    /// Bold text and entry titles.
    pub strong: Color,
    /// Links, targets and numbers.
    pub accent: Color,
    pub success: Color,
    pub warning: Color,
    pub caution: Color,
    pub error: Color,
}

impl Palette {
    pub const DEFAULT: Self = Self {
        base: Color::Rgb(0, 0, 0),
        panel: Color::Rgb(28, 28, 28),
        input: Color::Rgb(40, 40, 40),
        agent: Color::Rgb(34, 34, 34),
        user: Color::Rgb(44, 44, 44),
        selected: Color::Rgb(64, 64, 64),
        code_bg: Color::Rgb(16, 16, 16),
        edge: None,
        fg: Color::Rgb(222, 225, 230),
        muted: Color::Rgb(146, 153, 163),
        emphasis: Color::Rgb(0, 185, 250),
        strong: Color::Rgb(97, 157, 255),
        accent: Color::Rgb(0, 206, 233),
        success: Color::Rgb(0, 208, 147),
        warning: Color::Rgb(246, 185, 1),
        caution: Color::Rgb(255, 140, 40),
        error: Color::Rgb(255, 85, 85),
    };
}

impl Default for Palette {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Foreground colours for highlighted code, by token class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxPalette {
    pub text: Color,
    pub comment: Color,
    pub keyword: Color,
    pub literal: Color,
    pub number: Color,
    pub string: Color,
    pub label: Color,
    pub regexp: Color,
    pub operator: Color,
    pub heading: Color,
}

impl SyntaxPalette {
    pub const DEFAULT: Self = Self {
        text: Color::Rgb(222, 225, 230),
        comment: Color::Rgb(146, 153, 163),
        keyword: Color::Rgb(97, 157, 255),
        literal: Color::Rgb(0, 185, 250),
        number: Color::Rgb(0, 206, 233),
        string: Color::Rgb(0, 208, 147),
        label: Color::Rgb(0, 185, 250),
        regexp: Color::Rgb(246, 185, 1),
        operator: Color::Rgb(255, 102, 127),
        heading: Color::Rgb(0, 185, 250),
    };

    /// The colour of a token the highlighter drew in `color` under [`syntax_theme`].
    pub fn resolve(&self, color: SyntaxColor) -> Color {
        let class = SCOPES.get(usize::from(color.r));
        class.map_or(self.text, |(_, class)| class(self))
    }
}

impl Default for SyntaxPalette {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A token class, as the palette colour it is drawn in.
type Class = fn(&SyntaxPalette) -> Color;

/// Scope selectors and the token class each is coloured as. More specific selectors
/// override their containing string/keyword scope.
const SCOPES: [(&str, Class); 15] = [
    ("variable", |palette| palette.text),
    ("comment", |palette| palette.comment),
    (
        "keyword, storage, entity.name, support, constant, variable.function",
        |palette| palette.keyword,
    ),
    ("constant.language", |palette| palette.literal),
    ("constant.numeric", |palette| palette.number),
    ("string", |palette| palette.string),
    ("entity.name.label", |palette| palette.label),
    ("string.regexp", |palette| palette.regexp),
    ("keyword.operator", |palette| palette.operator),
    ("invalid", |palette| palette.operator),
    ("markup.heading", |palette| palette.heading),
    ("markup.bold, markup.italic", |palette| palette.string),
    ("markup.inserted", |palette| palette.string),
    ("markup.deleted", |palette| palette.operator),
    ("markup.changed", |palette| palette.regexp),
];

/// Foreground-only syntax theme. Consumers must leave UI backgrounds alone. The
/// highlighter takes explicit colours only, so a token's colour here is the number of
/// the selector that matched it, which [`SyntaxPalette::resolve`] turns into the
/// look's colour: one theme serves every look.
pub fn syntax_theme() -> SyntaxTheme {
    let numbered = |selector: usize| SyntaxColor {
        r: selector as u8,
        g: 0,
        b: 0,
        a: 255,
    };
    let mut theme = SyntaxTheme {
        settings: ThemeSettings {
            foreground: Some(numbered(SCOPES.len())),
            ..ThemeSettings::default()
        },
        ..SyntaxTheme::default()
    };
    for (selector, (scope, _)) in SCOPES.iter().enumerate() {
        theme.scopes.push(ThemeItem {
            scope: scope.parse().expect("valid built-in syntax selector"),
            style: StyleModifier {
                foreground: Some(numbered(selector)),
                ..StyleModifier::default()
            },
        });
    }
    theme
}

static LOOK: OnceLock<Look> = OnceLock::new();

/// Install the look the terminal is drawn in before the first frame: the product's
/// in full colour, otherwise the simple one beside the product's placeholder.
pub fn install(look: Look, colors: Colors) {
    let theme = match colors {
        Colors::Full => look.theme,
        Colors::Simple => Theme::SIMPLE,
    };
    let _ = LOOK.set(Look { theme, ..look });
}

/// The installed look. Until one is, Skyhook's, which a read does not settle: the look
/// is installed once the terminal has said which colours it draws.
pub fn look() -> &'static Look {
    LOOK.get().unwrap_or(&Look::SKYHOOK)
}

pub fn theme() -> &'static Theme {
    &look().theme
}
