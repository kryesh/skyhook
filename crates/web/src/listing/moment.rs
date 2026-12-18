//! The moments of a session a person may be told of as its row changes: it starts asking,
//! its turn fails, or its turn ends. Each live push includes the previous state.

use skyhook_display::SessionActivity;
use skyhook_display::session::{RootTurn, TurnKind};

use super::{Shown, Standing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment {
    /// It asks more than it did.
    Needs,
    /// Its root's turn stopped in a way that calls a person.
    Fails,
    /// Its root's turn ended.
    Finishes,
}

impl Moment {
    pub const ALL: [Self; 3] = [Self::Needs, Self::Fails, Self::Finishes];

    /// The first enabled moment of the transition: what it asks before how its turn went.
    pub fn of(activity: &SessionActivity, enabled: impl Fn(Self) -> bool) -> Option<Self> {
        let pushed = &activity.row.summary;
        let (was, now) = (activity.previous_asking, pushed.asking);
        Self::ALL
            .into_iter()
            .filter(|moment| enabled(*moment))
            .find(|moment| match moment {
                Self::Needs => now.approvals > was.approvals || now.questions > was.questions,
                Self::Fails => {
                    activity.previous_turn != TurnKind::Stopped
                        && matches!(
                            &pushed.turn, RootTurn::Stopped(failure) if failure.calls_person()
                        )
                }
                Self::Finishes => {
                    activity.previous_turn == TurnKind::Working && pushed.turn == RootTurn::Idle
                }
            })
    }

    /// A list row shows pending requests first. Don't describe those instead of the
    /// turn when it is the turn that raised the notification.
    pub fn body(self, shown: &Shown, now: i64) -> String {
        if self != Self::Needs && shown.standing == Standing::NeedsYou {
            self.words().to_owned()
        } else {
            shown.words(now)
        }
    }

    /// What a person turns it on by.
    pub fn words(self) -> &'static str {
        match self {
            Self::Needs => "Needs you",
            Self::Fails => "Turn failed",
            Self::Finishes => "Turn finished",
        }
    }

    /// Where a browser keeps whether it is on.
    pub fn key(self) -> &'static str {
        match self {
            Self::Needs => "skyhook.notify.needs",
            Self::Fails => "skyhook.notify.fails",
            Self::Finishes => "skyhook.notify.finishes",
        }
    }

    /// Whether it is on until a person says otherwise.
    pub fn unless_said(self) -> bool {
        !matches!(self, Self::Finishes)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::row;
    use super::*;
    use skyhook_display::Site;
    use skyhook_display::session::{Asking, TurnFailure};

    /// A rise in what it asks tells first; a turn that stops tells unless it was
    /// interrupted or had already stopped; a working turn that ends tells; a turn starting,
    /// asking less, and staying as it was tell nothing.
    #[test]
    fn a_row_tells_what_it_asks_then_how_its_turn_ended() {
        let working = RootTurn::Working { since: 1 };
        let failed = RootTurn::Stopped(TurnFailure::Cancelled);
        let asking = |approvals, questions| Asking {
            approvals,
            questions,
        };
        let told = |(turn, asks): (&RootTurn, Asking), (then, asked): (&RootTurn, Asking)| {
            let activity = SessionActivity {
                row: row(1, Site::Own, then.clone(), asked),
                previous_turn: turn.kind(),
                previous_asking: asks,
            };
            Moment::of(&activity, |_| true)
        };
        let none = Asking::default();
        let idle = &RootTurn::Idle;
        let interrupted = &RootTurn::Stopped(TurnFailure::Interrupted);
        let cases = [
            (
                (&working, none),
                (&working, asking(1, 0)),
                Some(Moment::Needs),
            ),
            (
                (&working, asking(1, 0)),
                (&working, asking(1, 2)),
                Some(Moment::Needs),
            ),
            (
                (&working, none),
                (&failed, asking(0, 1)),
                Some(Moment::Needs),
            ),
            ((&working, none), (&failed, none), Some(Moment::Fails)),
            ((idle, none), (&failed, none), Some(Moment::Fails)),
            ((&working, none), (idle, none), Some(Moment::Finishes)),
            ((&working, none), (interrupted, none), None),
            ((&failed, none), (&failed, none), None),
            ((interrupted, none), (&failed, none), None),
            ((idle, none), (&working, none), None),
            ((&working, asking(2, 0)), (&working, asking(1, 0)), None),
            ((idle, none), (idle, none), None),
        ];
        for (held, pushed, moment) in cases {
            assert_eq!(told(held, pushed), moment, "{held:?} then {pushed:?}");
        }
    }

    #[test]
    fn only_enabled_moments_compete_for_a_notification() {
        for (turn, outcome) in [
            (RootTurn::Stopped(TurnFailure::Cancelled), Moment::Fails),
            (RootTurn::Idle, Moment::Finishes),
        ] {
            let asking = Asking {
                questions: 1,
                approvals: 0,
            };
            let activity = SessionActivity {
                row: row(1, Site::Own, turn, asking),
                previous_turn: TurnKind::Working,
                previous_asking: Asking::default(),
            };
            let chosen =
                |enabled: &[Moment]| Moment::of(&activity, |moment| enabled.contains(&moment));
            assert_eq!(chosen(&[outcome, Moment::Needs]), Some(Moment::Needs));
            assert_eq!(chosen(&[]), None);
            let moment = chosen(&[outcome]).unwrap();
            assert_eq!(moment, outcome);
            let shown = Shown::of(&activity.row, None);
            assert_eq!(moment.body(&shown, 0), outcome.words());
        }
    }
}
