//! The dispatch rule of the upgrade step (docs/upgrade.md, "Order"), apart from the threads that
//! run the updaters.

use crate::adapters::updater;
use dfm_model::updater::Updater;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Waiting,
    Running,
    Done,
}

/// Where each declared updater of one upgrade step is, and which may start. An updater starts
/// when every earlier declared updater it conflicts with has ended (`Updater::conflicts`). The
/// one exception is `brew`: once it said which formulae its upgrade touches, a dependent that
/// needs none of them (`updater::brew_formulae`) starts while it runs.
pub(super) struct Schedule<'a> {
    updaters: &'a [Updater],
    slots: Vec<Slot>,
    touched: Option<BTreeSet<String>>,
}

impl<'a> Schedule<'a> {
    pub(super) fn new(updaters: &'a [Updater]) -> Self {
        Schedule {
            updaters,
            slots: vec![Slot::Waiting; updaters.len()],
            touched: None,
        }
    }

    /// The updaters that have not ended, started or not.
    pub(super) fn left(&self) -> usize {
        self.slots.iter().filter(|s| **s != Slot::Done).count()
    }

    /// brew is about to upgrade, touching these formulae.
    pub(super) fn brew_touches(&mut self, touched: BTreeSet<String>) {
        self.touched = Some(touched);
    }

    /// The waiting updaters that may start now, in declared order, now counted as running.
    /// `parked`: a row waits for brew to end for its tracked-file read, so no updater starts
    /// beside brew, which would share that read's window.
    pub(super) fn start(&mut self, parked: bool) -> Vec<usize> {
        let startable: Vec<usize> = (0..self.updaters.len())
            .filter(|i| self.slots[*i] == Slot::Waiting && self.may_start(*i, parked))
            .collect();
        for i in &startable {
            self.slots[*i] = Slot::Running;
        }
        startable
    }

    // Starting one updater never lets a later one of the same pass start: it was already not
    // done, and brew cannot start in a pass that releases its dependents (it said what it
    // touches, so it runs).
    fn may_start(&self, i: usize, parked: bool) -> bool {
        let u = self.updaters[i];
        let released = !parked
            && self.touched.as_ref().is_some_and(|t| {
                updater::brew_formulae(u).is_some_and(|f| f.iter().all(|x| !t.contains(*x)))
            });
        (0..i).all(|j| {
            self.slots[j] == Slot::Done
                || !self.updaters[j].conflicts(u)
                || (released && self.updaters[j] == Updater::Brew && self.slots[j] == Slot::Running)
        })
    }

    pub(super) fn end(&mut self, i: usize) {
        self.slots[i] = Slot::Done;
    }

    /// No updater starts any more: each waiting one ends unstarted.
    pub(super) fn halt(&mut self) {
        for s in &mut self.slots {
            if *s == Slot::Waiting {
                *s = Slot::Done;
            }
        }
    }

    /// Whether brew runs, and is not updater `i`.
    pub(super) fn brew_runs_beside(&self, i: usize) -> bool {
        (0..self.updaters.len())
            .any(|j| j != i && self.updaters[j] == Updater::Brew && self.slots[j] == Slot::Running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Updater::{
        Brew, Cargo, Claude, Codex, Go, Lefthook, Mise, Opencode, Rustup, SideChannels, Skills,
    };

    enum Ev {
        /// `start(false)` starts exactly these.
        Start(&'static [Updater]),
        /// `start(true)`, with a row parked, starts exactly these.
        StartParked(&'static [Updater]),
        End(Updater),
        Touches(&'static [&'static str]),
        Halt,
        Left(usize),
        /// Whether brew runs beside this updater.
        BrewBeside(Updater, bool),
    }
    use Ev::*;

    #[test]
    fn the_schedule_follows_conflicts_declared_order_and_brew_release() {
        let cases: &[(&str, &[Updater], &[Ev])] = &[
            (
                "updaters that do not conflict start together",
                &[Claude, Rustup, Opencode],
                &[Start(&[Claude, Rustup, Opencode]), Start(&[]), Left(3)],
            ),
            (
                "a dependent waits for brew to end",
                &[Brew, Mise, Opencode],
                &[
                    Start(&[Brew, Opencode]),
                    Start(&[]),
                    End(Brew),
                    Start(&[Mise]),
                ],
            ),
            (
                "of a conflicting pair, the one declared first runs first",
                &[Mise, Brew],
                &[Start(&[Mise]), End(Mise), Start(&[Brew])],
            ),
            (
                "a waiting updater holds back a later one that conflicts with it",
                &[Brew, Mise, Skills],
                &[
                    Start(&[Brew]),
                    End(Brew),
                    Start(&[Mise]),
                    Start(&[]),
                    End(Mise),
                    Start(&[Skills]),
                ],
            ),
            (
                "side-channels declared last waits for every other updater",
                &[Claude, Rustup, SideChannels],
                &[
                    Start(&[Claude, Rustup]),
                    End(Claude),
                    Start(&[]),
                    End(Rustup),
                    Start(&[SideChannels]),
                ],
            ),
            (
                "a dependent whose formulae brew does not touch starts beside brew",
                &[Brew, Codex, Lefthook],
                &[
                    Start(&[Brew]),
                    Touches(&["node@*", "lefthook"]),
                    Start(&[Codex]),
                    BrewBeside(Codex, true),
                    BrewBeside(Brew, false),
                    End(Brew),
                    BrewBeside(Codex, false),
                    Start(&[Lefthook]),
                ],
            ),
            (
                "a dependent whose formula brew touches waits for brew",
                &[Brew, Codex],
                &[
                    Start(&[Brew]),
                    Touches(&["git"]),
                    Start(&[]),
                    End(Brew),
                    Start(&[Codex]),
                ],
            ),
            (
                "cargo, agents and side-channels always wait for brew",
                &[Brew, Cargo],
                &[
                    Start(&[Brew]),
                    Touches(&[]),
                    Start(&[]),
                    End(Brew),
                    Start(&[Cargo]),
                ],
            ),
            (
                "a parked row keeps every dependent from starting beside brew",
                &[Brew, Codex],
                &[
                    Start(&[Brew]),
                    Touches(&[]),
                    StartParked(&[]),
                    Start(&[Codex]),
                ],
            ),
            (
                "a released dependent still waits for its other conflicts",
                &[Brew, Mise, Go],
                &[
                    Start(&[Brew]),
                    Touches(&[]),
                    Start(&[Mise]),
                    End(Mise),
                    Start(&[Go]),
                    BrewBeside(Go, true),
                ],
            ),
            (
                "a halt starts nothing more, and the running updaters still end",
                &[Brew, Mise, Opencode],
                &[
                    Start(&[Brew, Opencode]),
                    Halt,
                    Left(2),
                    End(Brew),
                    Start(&[]),
                    End(Opencode),
                    Left(0),
                ],
            ),
        ];
        for (what, declared, events) in cases {
            let mut s = Schedule::new(declared);
            let at = |u: &Updater| declared.iter().position(|d| d == u).expect("declared");
            for (n, ev) in events.iter().enumerate() {
                let started = |s: &mut Schedule, parked| -> Vec<Updater> {
                    s.start(parked).into_iter().map(|i| declared[i]).collect()
                };
                match ev {
                    Start(want) => assert_eq!(started(&mut s, false), *want, "{what}, event {n}"),
                    StartParked(want) => {
                        assert_eq!(started(&mut s, true), *want, "{what}, event {n}");
                    }
                    End(u) => s.end(at(u)),
                    Touches(t) => s.brew_touches(t.iter().map(|x| (*x).to_string()).collect()),
                    Halt => s.halt(),
                    Left(want) => assert_eq!(s.left(), *want, "{what}, event {n}"),
                    BrewBeside(u, want) => {
                        assert_eq!(s.brew_runs_beside(at(u)), *want, "{what}, event {n}");
                    }
                }
            }
        }
    }
}
