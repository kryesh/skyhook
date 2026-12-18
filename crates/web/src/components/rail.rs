//! The rail beside every signed-in screen: the wordmark, the places of the client with
//! their create actions, the list its holder gives, and at its foot the server it is
//! connected to and the account signed in. Narrow, it is the
//! bar of tabs under the screen: its places alone, those a phone's bar holds.

use leptos::prelude::*;

use super::{Button, Connected, IconName, NavItem, Size, Variant, Wordmark, narrow};
use crate::{listing::CreateLink, live::Link};

/// A place the rail leads to.
#[derive(Clone)]
pub struct NavLink {
    pub label: &'static str,
    pub icon: IconName,
    pub href: &'static str,
    /// The inline create link's label and destination, on wide screens.
    pub create: Option<CreateLink>,
    /// How many of what it holds need a person.
    pub alert: Signal<Option<u64>>,
    pub current: Signal<bool>,
    pub shown: Shown,
}

/// At which widths a place is in the rail.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Always,
    Wide,
    Narrow,
}

impl Shown {
    fn fits(self, narrow: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Wide => !narrow,
            Self::Narrow => narrow,
        }
    }
}

#[component]
pub fn Rail(
    nav: Vec<NavLink>,
    /// The page's connection to its server.
    link: Link,
    #[prop(into)] account: String,
    role: Signal<&'static str>,
    #[prop(into)] account_href: String,
    /// The list under the navigation.
    children: ChildrenFn,
) -> impl IntoView {
    let narrow = narrow();
    move || {
        let phone = narrow.get();
        let places = (nav.iter())
            .filter(|link| link.shown.fits(phone))
            .map(|link| view! {
                <div class="rail-place">
                    <NavItem label=link.label icon=link.icon href=link.href alert=link.alert current=link.current/>
                    {link.create.filter(|_| !phone).map(|create| view! {
                        <Button label=create.label variant=Variant::Secondary size=Size::Toolbar icon=IconName::Plus icon_only=true href=Some(Signal::stored(create.href.to_owned()))/>
                    })}
                </div>
            })
            .collect_view();
        let (account, account_href) = (account.clone(), account_href.clone());
        let children = children.clone();
        view! {
            <nav class="rail">
                {(!phone).then(|| view! { <div class="rail-wordmark"><Wordmark/></div> })}
                <div class="rail-nav">{places}</div>
                {(!phone).then(move || view! {
                    <div class="rail-list">{children()}</div>
                    <div class="rail-foot">
                        <Connected link=link/>
                        <div class="rail-account">
                            <span class="rail-account-who">
                                <span class="rail-account-name">{account}</span>
                                <span class="rail-account-role">{role}</span>
                            </span>
                            <Button label="Account" variant=Variant::Neutral size=Size::Row href=Some(Signal::stored(account_href))/>
                        </div>
                    </div>
                })}
            </nav>
        }
    }
}
