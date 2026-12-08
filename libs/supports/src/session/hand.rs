/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What was done by hand, kept with the set, so a set made again puts it
//! back (#408).

use serde::{Deserialize, Serialize};

use crate::model::Profile;
use crate::session::edit::{AddOptions, EditError, HandBraceRefusal};
use crate::session::{SupportSession, sid};
use crate::vec3::{P3, distance};

/// How far a tip of the new set may be from where a hand edit found one
/// (mm).
const SAME_TIP_MM: f64 = 0.5;

/// How a support was added by hand: hung by force or not, and the profile
/// it was drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredHow {
    pub(crate) attach: bool,
    pub(crate) profile: Profile,
}

impl StoredHow {
    pub(crate) fn of(how: &AddOptions, profile: &Profile) -> Self {
        StoredHow {
            attach: how.attach,
            profile: *profile,
        }
    }
}

/// One hand edit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "edit")]
pub(crate) enum HandEdit {
    Added {
        at: P3,
        normal: P3,
        how: StoredHow,
    },
    Removed {
        at: P3,
    },
    Moved {
        from: P3,
        to: P3,
        normal: P3,
        how: StoredHow,
    },
    Braced {
        a: P3,
        b: P3,
    },
    Unbraced {
        a: P3,
        b: P3,
    },
    Reshaped {
        at: P3,
        profile: Profile,
    },
}

impl HandEdit {
    /// The edit taken along with its model's move: `point` moves a point,
    /// `turn` a direction.
    pub(crate) fn carry(&mut self, point: &impl Fn(&mut P3), turn: &impl Fn(&mut P3)) {
        match self {
            HandEdit::Added { at, normal, .. } => {
                point(at);
                turn(normal);
            }
            HandEdit::Removed { at } | HandEdit::Reshaped { at, .. } => point(at),
            HandEdit::Moved {
                from, to, normal, ..
            } => {
                point(from);
                point(to);
                turn(normal);
            }
            HandEdit::Braced { a, b } | HandEdit::Unbraced { a, b } => {
                point(a);
                point(b);
            }
        }
    }

    fn kind(&self) -> HandEditKind {
        match self {
            HandEdit::Added { .. } | HandEdit::Removed { .. } => HandEditKind::Added,
            HandEdit::Moved { .. } => HandEditKind::Moved,
            HandEdit::Braced { .. } | HandEdit::Unbraced { .. } => HandEditKind::Braced,
            HandEdit::Reshaped { .. } => HandEditKind::Reshaped,
        }
    }

    fn at(&self) -> P3 {
        match self {
            HandEdit::Added { at, .. }
            | HandEdit::Removed { at }
            | HandEdit::Reshaped { at, .. } => *at,
            HandEdit::Moved { to, .. } => *to,
            HandEdit::Braced { a, .. } | HandEdit::Unbraced { a, .. } => *a,
        }
    }
}

/// What a hand edit did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandEditKind {
    Added,
    Moved,
    Braced,
    Reshaped,
}

/// Why a hand edit could not be put back on a set made again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LostWhy {
    SurfaceChanged,
    NoRoute,
    CannotAttach,
    CarriesOthers,
    BraceEndsGone,
    BraceRefused(HandBraceRefusal),
}

/// A hand edit a set made again could not keep.
#[derive(Debug, Clone, PartialEq)]
pub struct LostEdit {
    pub kind: HandEditKind,
    /// Where its tip touched the model.
    pub at: [f64; 3],
    pub why: LostWhy,
}

/// What putting a set's hand edits back on a run made again kept.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeptEdits {
    pub kept: usize,
    pub lost: Vec<LostEdit>,
    /// The old set did not record its hand edits.
    pub unrecorded: bool,
}

impl KeptEdits {
    pub fn total(&self) -> usize {
        self.kept + self.lost.len()
    }
}

fn lost_why(e: &EditError) -> LostWhy {
    match e {
        EditError::NothingThere => LostWhy::SurfaceChanged,
        EditError::CannotAttach(crate::session::AddNote::CarriesOthers) => LostWhy::CarriesOthers,
        EditError::CannotAttach(_) => LostWhy::CannotAttach,
        EditError::CannotBrace(why) => LostWhy::BraceRefused(*why),
        _ => LostWhy::NoRoute,
    }
}

/// How far the surface may have moved from a tip put back (mm).
const SURFACE_STILL_MM: f64 = 0.05;
/// How far it may have turned (the cosine of 15°).
const SURFACE_STILL_COS: f64 = 0.966;

impl SupportSession {
    /// Whether the model's surface still lies at `at`, facing `normal`.
    fn surface_still_at(&self, at: P3, normal: P3) -> bool {
        let world = self.world();
        let Some(near) = world.tree.nearest(at, SURFACE_STILL_MM) else {
            return false;
        };
        let now = SupportSession::surface_normal(&world, near.point, near.face);
        crate::vec3::dot(now, normal) >= SURFACE_STILL_COS
    }

    /// The support of this set whose tip is nearest `at`, within reach.
    fn tip_at(&self, at: P3) -> Option<u32> {
        self.set
            .supports
            .iter()
            .filter_map(|s| s.contact.map(|c| (distance(c.at, at), s.id)))
            .filter(|(d, _)| *d <= SAME_TIP_MM)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id)| id)
    }

    /// This session, a run made again on the models `old`'s supports stood
    /// on, with `old`'s hand edits put back where they still fit (#408).
    /// `None` once `cancelled`.
    pub fn with_hand_edits_of(
        &self,
        old: &SupportSession,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<(Self, KeptEdits)> {
        let mut out = self.clone();
        let mut kept = KeptEdits::default();
        for edit in &old.hand {
            if cancelled() {
                return None;
            }
            let result: Result<(), EditError> = match edit {
                HandEdit::Added { at, normal, how } => {
                    // Only where the surface still is, facing the same way.
                    if out.surface_still_at(*at, *normal) {
                        out.add_contact(*at, *normal, &how_of(how))
                    } else {
                        Err(EditError::NothingThere)
                    }
                }
                HandEdit::Removed { at } => {
                    if let Some(id) = out.tip_at(*at) {
                        out.remove_tips(&[sid(id)]).map(|_| ())
                    } else {
                        Ok(())
                    }
                }
                HandEdit::Moved {
                    from,
                    to,
                    normal,
                    how,
                } => {
                    if !out.surface_still_at(*to, *normal) {
                        Err(EditError::NothingThere)
                    } else {
                        match out.tip_at(*from) {
                            Some(id) => out.move_tip(&sid(id), *to, &how_of(how)),
                            None => out.add_at(*to, &how_of(how)),
                        }
                    }
                }
                HandEdit::Braced { a, b } => match out.brace_end_near(*a) {
                    Some(end) => out.add_brace(&end, *b),
                    None => Err(EditError::CannotBrace(HandBraceRefusal::NotAShaft)),
                },
                HandEdit::Unbraced { a, b } => {
                    let gone = out.set.braces.iter().find_map(|br| {
                        let (p, q) = out.set.brace_ends(br)?;
                        (distance(p, *a) <= SAME_TIP_MM && distance(q, *b) <= SAME_TIP_MM)
                            .then_some(br.id)
                    });
                    match gone {
                        Some(id) => out.remove_tips(&[format!("b{id}")]).map(|_| ()),
                        None => Ok(()),
                    }
                }
                HandEdit::Reshaped { at, profile } => match out.tip_at(*at) {
                    Some(id) => {
                        let size = crate::settings::size_of(profile, "");
                        out.reshape(&sid(id), &size)
                    }
                    None => Err(EditError::NothingThere),
                },
            };
            match result {
                Ok(()) => kept.kept += 1,
                Err(e) => kept.lost.push(LostEdit {
                    kind: edit.kind(),
                    at: edit.at(),
                    why: match (edit, &e) {
                        (
                            HandEdit::Braced { .. },
                            EditError::CannotBrace(HandBraceRefusal::NotAShaft),
                        ) => LostWhy::BraceEndsGone,
                        _ => lost_why(&e),
                    },
                }),
            }
        }
        Some((out, kept))
    }
}

fn how_of(how: &StoredHow) -> AddOptions {
    AddOptions {
        attach: how.attach,
        size: None,
        shape: Some(crate::session::HandShape(crate::settings::size_of(
            &how.profile,
            "",
        ))),
    }
}
