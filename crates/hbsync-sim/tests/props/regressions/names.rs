//! Regressions: names, moves, conflicts, filters, cycles and orphans.

use crate::common::*;
use hbsync_sim::{Action, Event, Sim};
use hbsync_types::NodeId;

#[test]
fn concurrent_edit_produces_a_conflict_copy() {
    let mut sim = Sim::new(2);
    let create = Action::CreateFile { parent: 0, name: 0 };
    sim.run(&[Event::Act {
        client: 0,
        action: create,
    }]);
    assert!(sim.quiesce(10));
    sim.run(&[
        Event::Act {
            client: 0,
            action: Action::Edit { file: 0 },
        },
        Event::Act {
            client: 1,
            action: Action::Edit { file: 0 },
        },
    ]);
    assert!(sim.quiesce(10));
    assert_eq!(sim.check(), Ok(()));
    assert!(sim.conflicts > 0);
}

#[test]
fn regression_three_clients_case_clash() {
    use Action::*;
    let events = [
        Event::Act {
            client: 1,
            action: CreateFile { parent: 0, name: 3 },
        },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 1 },
        },
        Event::Act {
            client: 1,
            action: CreateFile { parent: 0, name: 5 },
        },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 2 },
        },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 0 },
        },
        Event::Act {
            client: 2,
            action: CreateFolder {
                parent: 0,
                name: 13,
            },
        },
        Event::Plan { client: 2 },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 3 },
        },
        Event::Step { client: 2 },
        Event::Plan { client: 0 },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 0 },
        },
        Event::Step { client: 0 },
        Event::Act {
            client: 1,
            action: Delete { node: 0 },
        },
        Event::Act {
            client: 0,
            action: Delete { node: 15 },
        },
        Event::Act {
            client: 1,
            action: CreateFile { parent: 0, name: 7 },
        },
        Event::Plan { client: 1 },
        Event::Step { client: 1 },
        Event::Step { client: 1 },
    ];
    run(3, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn regression_user_move_into_clashing_folder() {
    use Action::*;
    let events = [
        Event::Act {
            client: 0,
            action: CreateFolder { parent: 0, name: 0 },
        },
        Event::Act {
            client: 0,
            action: Move {
                node: 0,
                parent: 1,
                name: 9,
            },
        },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 0 },
        },
        Event::Act {
            client: 0,
            action: CreateFile {
                parent: 0,
                name: 14,
            },
        },
        Event::Act {
            client: 1,
            action: CreateFile {
                parent: 0,
                name: 15,
            },
        },
        Event::Plan { client: 1 },
        Event::Act {
            client: 0,
            action: Edit { file: 0 },
        },
        Event::Step { client: 1 },
        Event::Act {
            client: 0,
            action: Edit { file: 0 },
        },
        Event::Plan { client: 0 },
        Event::Plan { client: 0 },
        Event::Act {
            client: 0,
            action: Edit { file: 0 },
        },
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
        Event::Act {
            client: 1,
            action: CreateFolder { parent: 0, name: 0 },
        },
        Event::Act {
            client: 0,
            action: Delete { node: 2 },
        },
        Event::Plan { client: 0 },
        Event::Act {
            client: 1,
            action: CreateFile { parent: 8, name: 0 },
        },
        Event::Plan { client: 1 },
        Event::Step { client: 1 },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 0 },
        },
        Event::Act {
            client: 1,
            action: Move {
                node: 1,
                parent: 9,
                name: 0,
            },
        },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 0 },
        },
    ];
    run(2, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

/// A folder moved remotely into a place one client ignores, while that client holds a new
/// item in it (detached), then more moves around it.
#[test]
fn regression_detached_folder() {
    use Action::*;
    let act = |client, action| Event::Act { client, action };
    let events = [
        act(0, CreateFolder { parent: 0, name: 0 }),
        Event::Plan { client: 0 },
        act(0, CreateFile { parent: 5, name: 0 }),
        act(0, CreateJunk { parent: 0 }),
        act(
            0,
            CreateFolder {
                parent: 1,
                name: 13,
            },
        ),
        act(0, CreateFile { parent: 1, name: 0 }),
        act(0, CreateFolder { parent: 3, name: 8 }),
        Event::Step { client: 0 },
        act(0, CreateJunk { parent: 0 }),
        Event::Plan { client: 1 },
        act(
            1,
            CreateFile {
                parent: 0,
                name: 13,
            },
        ),
        Event::Step { client: 1 },
        act(0, CreateFile { parent: 0, name: 5 }),
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
        Event::Step { client: 0 },
        act(1, CreateFolder { parent: 6, name: 0 }),
        Event::Step { client: 0 },
        act(0, CreateFolder { parent: 0, name: 3 }),
        Event::Plan { client: 1 },
        Event::Step { client: 1 },
        act(
            0,
            Move {
                node: 0,
                parent: 11,
                name: 1,
            },
        ),
    ];
    run(2, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Three clients, junk and a client that ignores `d` among concurrent creates, moves and
/// edits.
#[test]
fn regression_three_clients_with_filters() {
    use Action::*;
    let act = |client, action| Event::Act { client, action };
    let events = [
        act(0, CreateFolder { parent: 0, name: 0 }),
        Event::Plan { client: 0 },
        act(0, CreateFile { parent: 0, name: 0 }),
        act(0, CreateFile { parent: 0, name: 0 }),
        Event::Step { client: 0 },
        Event::Plan { client: 1 },
        act(0, CreateFile { parent: 6, name: 0 }),
        act(2, CreateFile { parent: 0, name: 6 }),
        act(0, CreateFile { parent: 0, name: 0 }),
        act(
            2,
            CreateFile {
                parent: 0,
                name: 13,
            },
        ),
        act(0, Delete { node: 0 }),
        act(0, CreateFolder { parent: 0, name: 0 }),
        Event::Step { client: 1 },
        act(0, Edit { file: 0 }),
        act(1, CreateJunk { parent: 0 }),
        act(1, CreateFile { parent: 2, name: 0 }),
        act(
            0,
            Move {
                node: 0,
                parent: 1,
                name: 13,
            },
        ),
        act(0, CreateFile { parent: 0, name: 1 }),
        Event::Plan { client: 1 },
        act(0, CreateFile { parent: 0, name: 1 }),
        Event::Step { client: 1 },
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
        act(
            0,
            Move {
                node: 0,
                parent: 1,
                name: 2,
            },
        ),
    ];
    run(3, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn regression_fork_onto_a_name_that_stays_taken() {
    use Action::*;
    use Event::*;
    let events = [
        Act {
            client: 1,
            action: CreateFolder { parent: 9, name: 6 },
        },
        Act {
            client: 2,
            action: CreateFile {
                parent: 14,
                name: 10,
            },
        },
        Step { client: 0 },
        Step { client: 1 },
        Plan { client: 0 },
        Plan { client: 1 },
        Act {
            client: 1,
            action: CreateFolder { parent: 9, name: 7 },
        },
        Plan { client: 2 },
        Act {
            client: 1,
            action: Edit { file: 13 },
        },
        Step { client: 0 },
        Step { client: 0 },
        Step { client: 1 },
        Step { client: 2 },
        Plan { client: 2 },
        Step { client: 1 },
        Act {
            client: 2,
            action: Move {
                node: 3,
                parent: 12,
                name: 3,
            },
        },
        Plan { client: 0 },
        Step { client: 1 },
        Plan { client: 1 },
        Plan { client: 2 },
        Act {
            client: 0,
            action: CreateFile {
                parent: 13,
                name: 13,
            },
        },
        Plan { client: 0 },
        Step { client: 2 },
        Act {
            client: 2,
            action: Delete { node: 4 },
        },
        Act {
            client: 1,
            action: Move {
                node: 7,
                parent: 10,
                name: 3,
            },
        },
        Step { client: 0 },
        Step { client: 2 },
        Act {
            client: 2,
            action: CreateFile { parent: 0, name: 7 },
        },
        Step { client: 0 },
        Act {
            client: 1,
            action: ToggleIgnore,
        },
        Step { client: 0 },
        Act {
            client: 2,
            action: Edit { file: 4 },
        },
        Act {
            client: 1,
            action: Edit { file: 4 },
        },
        Plan { client: 2 },
        Step { client: 0 },
        Act {
            client: 1,
            action: Edit { file: 15 },
        },
        Step { client: 2 },
        Act {
            client: 0,
            action: Edit { file: 15 },
        },
        Step { client: 1 },
        Act {
            client: 0,
            action: CreateJunk { parent: 4 },
        },
        Act {
            client: 0,
            action: Edit { file: 11 },
        },
        Act {
            client: 0,
            action: Edit { file: 13 },
        },
        Step { client: 2 },
        Step { client: 2 },
        Step { client: 0 },
        Act {
            client: 0,
            action: Move {
                node: 5,
                parent: 12,
                name: 9,
            },
        },
        Act {
            client: 2,
            action: CreateFile {
                parent: 13,
                name: 2,
            },
        },
        Act {
            client: 2,
            action: CreateFile { parent: 6, name: 5 },
        },
        Act {
            client: 1,
            action: Move {
                node: 6,
                parent: 6,
                name: 7,
            },
        },
        Step { client: 0 },
        Step { client: 0 },
        Step { client: 0 },
        Plan { client: 2 },
        Plan { client: 0 },
        Step { client: 1 },
        Act {
            client: 2,
            action: CreateFile {
                parent: 15,
                name: 9,
            },
        },
        Plan { client: 2 },
        Act {
            client: 1,
            action: ToggleIgnore,
        },
        Act {
            client: 1,
            action: CreateFolder {
                parent: 12,
                name: 12,
            },
        },
        Step { client: 0 },
        Step { client: 2 },
        Act {
            client: 0,
            action: Move {
                node: 12,
                parent: 1,
                name: 5,
            },
        },
        Act {
            client: 2,
            action: CreateFile {
                parent: 10,
                name: 11,
            },
        },
        Plan { client: 1 },
        Plan { client: 2 },
        Act {
            client: 1,
            action: Move {
                node: 12,
                parent: 14,
                name: 1,
            },
        },
        Act {
            client: 1,
            action: ToggleIgnore,
        },
        Act {
            client: 0,
            action: Move {
                node: 11,
                parent: 4,
                name: 8,
            },
        },
        Act {
            client: 2,
            action: Edit { file: 14 },
        },
        Step { client: 2 },
    ];
    run(3, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn regression_forget_of_a_cycle_of_bases() {
    use Action::*;
    use Event::*;
    let events = [
        Act {
            client: 2,
            action: CreateFolder { parent: 0, name: 0 },
        },
        Act {
            client: 2,
            action: CreateFolder { parent: 0, name: 0 },
        },
        Act {
            client: 2,
            action: CreateJunk { parent: 0 },
        },
        Act {
            client: 2,
            action: CreateFolder {
                parent: 10,
                name: 0,
            },
        },
        Plan { client: 2 },
        Step { client: 2 },
        Step { client: 2 },
        Step { client: 2 },
        Act {
            client: 2,
            action: CreateJunk { parent: 1 },
        },
        Act {
            client: 2,
            action: Move {
                node: 3,
                parent: 3,
                name: 1,
            },
        },
        Act {
            client: 2,
            action: Move {
                node: 0,
                parent: 6,
                name: 5,
            },
        },
        Act {
            client: 2,
            action: Move {
                node: 13,
                parent: 3,
                name: 13,
            },
        },
        Plan { client: 2 },
        Step { client: 2 },
        Act {
            client: 2,
            action: ToggleIgnore,
        },
    ];
    run(3, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Found by a 150,000-case run: client 1 starts ignoring `d` between planning its download and
/// running it, and stops again before its next plan. A rule change counts from the next run
/// (the executor holds one filter for its run): the download settles, and a tag removed on the
/// drive later stays removed. Settled with the new rule, `d` had no base, and its next plan
/// merged the tags as if both sides had made the file.
#[test]
fn regression_a_rule_change_counts_from_the_next_plan() {
    use Action::*;
    let (c0, c1) = (|| 0, || 1);
    let act = |client, action| Event::Act { client, action };
    let events = [
        act(c1(), ToggleIgnore), // client 1 syncs `d`
        act(c0(), CreateFile { parent: 0, name: 5 }),
        act(c0(), Tag { node: 0, tag: 1 }), // Work
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
        Event::Plan { client: 1 },
        act(c1(), ToggleIgnore),
        Event::Step { client: 1 },
        act(c1(), ToggleIgnore),
        act(c0(), Tag { node: 0, tag: 1 }), // Work removed
        act(c0(), Edit { file: 0 }),
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
    ];
    run(2, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Found by a 150,000-case run (2026-10-16): two devices hold the same file without a base,
/// both edited against the drive, and fork it. The copy id was the same for both (`fork_id`:
/// same node, same bytes, no base version), and the first device's copy was on the drive
/// (detached) when the second planned its fork: the copy's merged state was the drive's node,
/// not the fork's, so the fork took no name and the copy was created on the drive as "". Each
/// computer now makes its own copy, under its own id.
#[test]
fn regression_two_devices_fork_their_own_copies() {
    use hbsync_sim::Action::*;
    use hbsync_sim::Event::*;
    let events = [
        Act {
            client: 2,
            action: CreateFolder { parent: 0, name: 1 },
        },
        Act {
            client: 2,
            action: CreateFile { parent: 2, name: 0 },
        },
        Act {
            client: 1,
            action: CreateFile {
                parent: 0,
                name: 11,
            },
        },
        Plan { client: 2 },
        Step { client: 2 },
        Step { client: 2 },
        Plan { client: 0 },
        Act {
            client: 2,
            action: Move {
                node: 1,
                parent: 1,
                name: 8,
            },
        },
        Act {
            client: 1,
            action: CreateFile { parent: 0, name: 9 },
        },
        Plan { client: 1 },
        Plan { client: 2 },
        Step { client: 2 },
        Step { client: 1 },
        Act {
            client: 2,
            action: CreateFile { parent: 1, name: 5 },
        },
        Step { client: 1 },
        Act {
            client: 1,
            action: CreateFile { parent: 1, name: 0 },
        },
        Step { client: 1 },
        Act {
            client: 2,
            action: Delete { node: 15 },
        },
        Step { client: 1 },
        Step { client: 1 },
        Act {
            client: 2,
            action: Edit { file: 8 },
        },
        Step { client: 0 },
        Plan { client: 2 },
        Step { client: 2 },
        Step { client: 0 },
        Step { client: 2 },
        Plan { client: 1 },
        Step { client: 1 },
        Step { client: 2 },
        Step { client: 2 },
        Step { client: 1 },
        Plan { client: 1 },
        Plan { client: 2 },
        Step { client: 2 },
        Step { client: 1 },
        Step { client: 2 },
    ];
    run(3, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

/// c0 detaches its edited copy of the held role folder; the phone moves the file to the top,
/// c0 downloads it there, then ignores its new name: detached again, it got the id of its first
/// detached copy, and the download overwrote the edit.
#[test]
fn regression_detached_again_while_the_first_copy_lives() {
    use hbsync_sim::Action::{CreateFile, CreateFolder, Delete, Edit, Move, Phone, ToggleIgnore};
    let act = |client, action| Event::Act { client, action };
    let (plan, step) = (
        |client| Event::Plan { client },
        |client| Event::Step { client },
    );
    let events = [
        act(2, CreateFolder { parent: 0, name: 0 }),
        act(2, ToggleIgnore),
        act(2, CreateFile { parent: 2, name: 0 }),
        act(0, Phone { op: 4, pick: 5 }),
        act(2, Delete { node: 0 }),
        act(2, ToggleIgnore),
        act(2, ToggleIgnore),
        act(0, Edit { file: 0 }),
        act(0, Phone { op: 0, pick: 0 }),
        plan(0),
        act(2, ToggleIgnore),
        act(0, ToggleIgnore),
        act(0, Phone { op: 11, pick: 8 }),
        act(1, CreateFile { parent: 0, name: 0 }),
        plan(2),
        step(2),
        act(
            2,
            Move {
                node: 0,
                parent: 0,
                name: 13,
            },
        ),
        act(2, CreateFile { parent: 0, name: 0 }),
        step(0),
        plan(2),
        step(0),
        step(2),
        plan(0),
        step(0),
        step(0),
        step(2),
        step(0),
        step(0),
        step(0),
    ];
    if let Err(e) = run_with(3, None, Sim::with_role_folder_held, &events) {
        panic!("{e}");
    }
}

/// Another app deletes folder b outright, which c2 made with a file in it; the other two
/// computers never had it. Both find the file with no folder and plan, before either runs:
/// both make Recovered files and move the file into it. One folder, one copy of the file, no
/// conflict copies, and the computer that made b lets go of it.
#[test]
fn regression_two_computers_recover_the_same_orphan_at_once() {
    use Action::*;
    let mut sim = Sim::new(3);
    let act = |client, action| Event::Act { client, action };
    let (b, c) = (1, 3); // NAMES: "b", "c.txt"
    let root = sim.pick(2, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        2,
        CreateFolder {
            parent: root,
            name: b,
        },
    )]);
    let folder = sim.item(2, "b").expect("b");
    let parent = sim.pick(2, folder, true).expect("b");
    sim.run(&[
        act(2, CreateFile { parent, name: c }),
        Event::Plan { client: 2 },
        Event::Step { client: 2 },
        Event::Step { client: 2 },
        Event::Step { client: 2 },
    ]);
    let pick = sim.stopped_pick(folder).expect("b on the drive");
    sim.run(&[act(0, DeleteOutright { pick })]);
    assert!(
        !sim.server_paths().iter().any(|p| p == "b"),
        "gone for good"
    );
    sim.run(&[Event::Plan { client: 0 }, Event::Plan { client: 1 }]);
    for _ in 0..6 {
        sim.run(&[Event::Step { client: 0 }, Event::Step { client: 1 }]);
    }
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    assert_eq!(
        sim.server_paths(),
        ["Recovered files", "Recovered files/c.txt"],
    );
    for client in 0..3 {
        assert!(
            sim.item(client, "Recovered files/c.txt").is_some(),
            "c{client}"
        );
    }
}

/// c1 (Linux) tags its new folder "x\ny" and sends it up; then deletes the folder, which c2
/// renames meanwhile, so the delete loses and c1 makes the folder again. c1 dies before its
/// commit, and the user renames the folder: recovery takes it for a new item (a new id).
/// The add was on the drive's node, and stays there; the new item doesn't hold the tag. The
/// oracle moved the add to the new id all the same, and reported the tag lost there
/// (`cc 67c5f487…`).
#[test]
fn regression_a_sent_add_stays_with_its_node_when_the_item_gets_a_new_id() {
    use hbsync_sim::Action::{CreateFile, CreateFolder, Delete, Move, Tag};
    let act = |client, action| Event::Act { client, action };
    let plan = |client| Event::Plan { client };
    let step = |client| Event::Step { client };
    let crash = |client| Event::Crash { client };
    let events = [
        act(1, CreateFolder { parent: 0, name: 6 }),
        act(
            1,
            CreateFile {
                parent: 1,
                name: 10,
            },
        ),
        act(1, Tag { node: 0, tag: 3 }),
        plan(1),
        step(1),
        act(1, Delete { node: 6 }),
        plan(2),
        act(1, CreateFile { parent: 0, name: 3 }),
        step(2),
        act(
            2,
            Move {
                node: 0,
                parent: 5,
                name: 2,
            },
        ),
        plan(2),
        act(1, Delete { node: 0 }),
        step(2),
        plan(1),
        crash(1),
        act(
            1,
            Move {
                node: 2,
                parent: 5,
                name: 6,
            },
        ),
    ];
    run_with(3, None, Sim::with_split_downloads, &events)
        .map_err(|e| e.to_string())
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Another app moved c.txt into the file d, which every main client ignores (c0 since just
/// now, d synced before): d isn't leaving the drive while it holds c.txt (a file is judged as
/// a folder is), and c.txt stays in d, where no client syncs it (`cc` of
/// `orphans_are_recovered_without_loss`).
#[test]
fn regression_a_node_in_an_ignored_file_stays_with_it() {
    use Action::*;
    let act = |client, action| Event::Act { client, action };
    let events = [
        act(0, Phone { op: 3, pick: 0 }),
        act(
            3,
            CreateFile {
                parent: 0,
                name: 13,
            },
        ),
        act(0, Restore { node: 0 }),
        act(2, ToggleIgnore),
        act(0, Edit { file: 0 }),
        act(3, MoveAcross { file: 0 }),
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
        act(0, IntoFile { pick: 1, file: 6 }),
        act(0, CreateFile { parent: 0, name: 0 }),
        act(0, CreateFile { parent: 0, name: 0 }),
        act(0, ToggleIgnore),
        act(0, CreateFile { parent: 0, name: 0 }),
    ];
    if let Err(e) = run_with(3, None, Sim::with_role_device, &events) {
        panic!("{e}");
    }
}

/// Another app moves the folder b into the file c.txt: every main client moves it into
/// Recovered files on the drive, with what is in it, and they converge.
#[test]
fn regression_a_folder_moved_into_a_file_is_recovered() {
    use Action::*;
    let mut sim = Sim::new(3);
    let act = |client, action| Event::Act { client, action };
    let (b, c, d) = (1, 3, 5); // NAMES: "b", "c.txt", "d"
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        0,
        CreateFolder {
            parent: root,
            name: b,
        },
    )]);
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        0,
        CreateFile {
            parent: root,
            name: c,
        },
    )]);
    let folder = sim.item(0, "b").expect("b");
    let parent = sim.pick(0, folder, true).expect("b");
    sim.run(&[act(0, CreateFile { parent, name: d })]);
    assert!(sim.quiesce(30), "no convergence");
    let file = sim.item(0, "c.txt").expect("c.txt");
    let (pick, file) = sim.file_move_picks(folder, file).expect("on the drive");
    sim.run(&[act(1, IntoFile { pick, file })]);
    assert!(
        sim.server_paths().iter().any(|p| p == "c.txt/b"),
        "{:?}",
        sim.server_paths()
    );
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    let paths = sim.server_paths();
    assert!(
        paths.iter().any(|p| p == "Recovered files/b/d"),
        "{paths:?}"
    );
}

/// A write's answer and another device's change that a pull recorded before it ([`Action::Meanwhile`]):
/// the change stands, everywhere. A rename's answer and a removal after it: the file goes to
/// Recently deleted on every client. A removal's answer and a restore after it: the file is back
/// on every client.
#[test]
fn regression_a_change_pulled_before_an_answer_stands() {
    use Action::*;
    let mut sim = Sim::new(2);
    sim.run(&[
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 0 },
        },
        Event::Act {
            client: 0,
            action: CreateFile { parent: 0, name: 1 },
        },
    ]);
    assert!(sim.quiesce(10));
    let file = sim.item(0, "a").expect("a");
    let pick = sim.pick(0, file, false).expect("a pick");
    // Renamed to "c.txt", removed meanwhile by another device.
    sim.run(&[
        Event::Act {
            client: 0,
            action: Move {
                node: pick,
                parent: 0,
                name: 3,
            },
        },
        Event::Act {
            client: 0,
            action: Meanwhile { op: 0 },
        },
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
    ]);
    assert!(sim.is_removed(file), "{:?}", sim.server_paths());
    assert!(sim.quiesce(10));
    sim.check().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(sim.item(0, "c.txt"), None, "the removal stands");
    assert_eq!(sim.item(1, "c.txt"), None);

    // Deleted here, restored meanwhile by another device.
    let other = sim.item(0, "b").expect("b");
    let pick = sim.pick(0, other, false).expect("b pick");
    sim.run(&[
        Event::Act {
            client: 0,
            action: Delete { node: pick },
        },
        Event::Act {
            client: 0,
            action: Meanwhile { op: 0 },
        },
        Event::Plan { client: 0 },
        Event::Step { client: 0 },
    ]);
    assert!(!sim.is_removed(other), "restored: {:?}", sim.server_paths());
    assert!(sim.quiesce(10));
    sim.check().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(sim.item(0, "b"), Some(other), "the restore stands");
    assert_eq!(sim.item(1, "b"), Some(other));
}

/// Seed bf84d30f, a known limit (the in-flight family, the user's call: not now): c0's write
/// carrying its Red lands, and another device removes the folder before the answer is
/// recorded; c0's base never takes Red as on the drive, so once the folder is back c0 sends
/// Red up again, over c1's later removal. The oracle names it.
#[test]
fn regression_an_add_whose_answer_was_superseded_is_a_known_limit() {
    use Action::*;
    use Event::*;
    let limits = known_limits_of(
        3,
        &[
            Act {
                client: 1,
                action: CreateJunk { parent: 0 },
            },
            Act {
                client: 1,
                action: CreateFolder {
                    parent: 0,
                    name: 11,
                },
            },
            Act {
                client: 1,
                action: CreateFile { parent: 0, name: 1 },
            },
            Act {
                client: 0,
                action: CreateFolder { parent: 0, name: 3 },
            },
            Plan { client: 1 },
            Act {
                client: 0,
                action: CreateFile { parent: 0, name: 0 },
            },
            Step { client: 1 },
            Act {
                client: 0,
                action: Meanwhile { op: 0 },
            },
            Act {
                client: 0,
                action: Tag { node: 2, tag: 0 },
            },
            Plan { client: 0 },
            Step { client: 0 },
            Step { client: 0 },
            Act {
                client: 0,
                action: ListDeleted,
            },
            Act {
                client: 0,
                action: EmptyListed,
            },
            Plan { client: 0 },
            Step { client: 0 },
            Plan { client: 1 },
            Act {
                client: 0,
                action: CreateFile { parent: 0, name: 0 },
            },
            Act {
                client: 0,
                action: CreateFile { parent: 0, name: 0 },
            },
            Act {
                client: 1,
                action: CreateFile { parent: 0, name: 2 },
            },
            Act {
                client: 0,
                action: CreateFile { parent: 0, name: 0 },
            },
            Step { client: 1 },
            Act {
                client: 1,
                action: Tag { node: 13, tag: 12 },
            },
        ],
    );
    // That case alone.
    assert_eq!(limits.len(), 1, "{limits:?}");
    assert!(
        limits[0].starts_with("AnswerSuperseded") && limits[0].ends_with(" Red"),
        "{limits:?}"
    );
}

/// c2 makes b/d/c.txt; another app deletes folder b for good, its folder d left live: an
/// orphan. c1 ignores everything named d (§10), so Recovered files/d is no place it syncs: it
/// leaves the orphan to the computers that do. Brought in, d would have read as an item c1
/// stopped syncing and left the drive, another device's file with it. The others recover it;
/// nothing goes to Recently deleted.
#[test]
fn regression_an_orphan_at_a_place_a_computer_ignores_stays_on_the_drive() {
    use Action::*;
    let mut sim = Sim::new(3).with_narrow_check();
    let act = |client, action| Event::Act { client, action };
    let (b, c, d) = (1, 3, 5); // NAMES: "b", "c.txt", "d"
    // c1, an odd one, ignores everything named d.
    let root = sim.pick(2, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        2,
        CreateFolder {
            parent: root,
            name: b,
        },
    )]);
    let folder = sim.item(2, "b").expect("b");
    let parent = sim.pick(2, folder, true).expect("b");
    sim.run(&[act(2, CreateFolder { parent, name: d })]);
    let inner = sim.item(2, "b/d").expect("b/d");
    let parent = sim.pick(2, inner, true).expect("b/d");
    sim.run(&[
        act(2, CreateFile { parent, name: c }),
        Event::Plan { client: 2 },
        Event::Step { client: 2 },
        Event::Step { client: 2 },
        Event::Step { client: 2 },
        Event::Step { client: 2 },
    ]);
    let pick = sim.stopped_pick(folder).expect("b on the drive");
    sim.run(&[act(0, DeleteOutright { pick })]);
    // c1 plans first, alone.
    sim.run(&[Event::Plan { client: 1 }]);
    for _ in 0..4 {
        sim.run(&[Event::Step { client: 1 }]);
    }
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    assert_eq!(
        sim.server_paths(),
        [
            "Recovered files",
            "Recovered files/d",
            "Recovered files/d/c.txt"
        ],
    );
    assert!(sim.item(1, "Recovered files/d").is_none(), "c1 ignores d");
    for client in [0, 2] {
        assert!(
            sim.item(client, "Recovered files/d/c.txt").is_some(),
            "c{client}"
        );
    }
}

/// c1 moves folder `A` out of `a` to the top (renamed), then `a` into it: a swap here. In pages
/// of one node `a` was planned first, with `A` where the drive has it (inside `a`, its own page
/// to plan): `a`'s move made a cycle, and its repair undid the user's move. Now `a` waits to be
/// planned with `A`, and both moves go, as planned whole (seed 83ec0d17).
#[test]
fn regression_a_swap_of_a_folder_and_the_one_in_it_planned_in_pages() {
    use Action::*;
    let acts = [
        (0, CreateFolder { parent: 3, name: 0 }, false),
        (
            0,
            CreateFolder {
                parent: 12,
                name: 2,
            },
            false,
        ),
        (1, Colour { node: 5, tag: 1 }, true),
        (
            1,
            Move {
                node: 1,
                parent: 5,
                name: 6,
            },
            false,
        ),
        (
            1,
            Move {
                node: 14,
                parent: 4,
                name: 11,
            },
            false,
        ),
        (1, Purge, true),
    ];
    let end = |pages: Option<usize>| {
        let sim = replay_in_pages(&acts, pages);
        sim.server_paths()
    };
    let whole = end(None);
    assert_eq!(whole.len(), 2, "{whole:?}");
    assert!(whole[1].starts_with(&whole[0]), "a in A: {whole:?}");
    assert_eq!(end(Some(1)), whole, "in pages of one");
}

/// Another app moves `d` into the file `c.txt`, and another device removes `c.txt` before any
/// main client recovers `d`: a removed file takes nothing along, so `d` is still an orphan for
/// Recovered files, as in a live file (§6.3). Taken along, it was deleted here and left on the
/// drive below the removed file, where nothing lists it.
#[test]
fn regression_what_is_in_a_removed_file_is_recovered() {
    use Action::*;
    let mut sim = Sim::new(3);
    let act = |client, action| Event::Act { client, action };
    let (c, d) = (3, 5); // NAMES: "c.txt", "d"
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        0,
        CreateFile {
            parent: root,
            name: c,
        },
    )]);
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        0,
        CreateFile {
            parent: root,
            name: d,
        },
    )]);
    assert!(sim.quiesce(30), "no convergence");
    let (file, node) = (
        sim.item(0, "c.txt").expect("c.txt"),
        sim.item(0, "d").expect("d"),
    );
    // c1 edits c.txt and plans its upload; then the app moves d into it, and once the upload
    // lands another device removes c.txt.
    let edit = sim.file_pick(1, file).expect("c.txt on 1");
    sim.run(&[
        act(1, Edit { file: edit }),
        act(1, Meanwhile { op: 0 }),
        Event::Plan { client: 1 },
    ]);
    let (pick, into) = sim.file_move_picks(node, file).expect("on the drive");
    sim.run(&[act(2, IntoFile { pick, file: into })]);
    for _ in 0..20 {
        if sim.is_removed(file) {
            break;
        }
        sim.run(&[Event::Step { client: 1 }]);
    }
    let paths = sim.server_paths();
    assert!(sim.is_removed(file), "c.txt removed: {paths:?}");
    assert!(
        !sim.is_removed(node) && !paths.iter().any(|p| p.ends_with("/d")),
        "d still in c.txt: {paths:?}"
    );
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    let paths = sim.server_paths();
    assert!(paths.iter().any(|p| p == "Recovered files/d"), "{paths:?}");
}

/// Another app moves `d` into the file `b/c.txt` while client 0's delete of folder `b` is
/// planned; the delete then lands: `b`'s removal takes `c.txt` along, but not what is in it (a
/// file takes nothing along), so `d` goes to Recovered files, as from a live file (§6.3).
/// Taken along through the file, it was deleted on every client, left live on the drive, and
/// came back in Recovered files only once the purge removed `c.txt`.
#[test]
fn regression_what_is_in_a_file_in_a_removed_folder_is_recovered() {
    use Action::*;
    let mut sim = Sim::new(3);
    let act = |client, action| Event::Act { client, action };
    let (b, c, d) = (1, 3, 5); // NAMES: "b", "c.txt", "d"
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        0,
        CreateFolder {
            parent: root,
            name: b,
        },
    )]);
    let folder = sim.item(0, "b").expect("b");
    let parent = sim.pick(0, folder, true).expect("b");
    sim.run(&[act(0, CreateFile { parent, name: c })]);
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        0,
        CreateFile {
            parent: root,
            name: d,
        },
    )]);
    assert!(sim.quiesce(30), "no convergence");
    let (file, node) = (
        sim.item(0, "b/c.txt").expect("b/c.txt"),
        sim.item(0, "d").expect("d"),
    );
    let pick = sim.pick(0, folder, false).expect("b on 0");
    sim.run(&[act(0, Delete { node: pick }), Event::Plan { client: 0 }]);
    let (pick, into) = sim.file_move_picks(node, file).expect("on the drive");
    sim.run(&[act(2, IntoFile { pick, file: into })]);
    for _ in 0..20 {
        if sim.is_removed(folder) {
            break;
        }
        sim.run(&[Event::Step { client: 0 }]);
    }
    let paths = sim.server_paths();
    assert!(sim.is_removed(folder), "b removed: {paths:?}");
    assert!(!sim.is_removed(node), "d still in c.txt: {paths:?}");
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    let paths = sim.server_paths();
    assert!(paths.iter().any(|p| p == "Recovered files/d"), "{paths:?}");
}

/// c1 has `a/a/a/a` (three folders and a file), new; c0's file `A` clashes with c1's folder `a`
/// (case-insensitive). In pages of 4, c1's first page (the folders and `A`) is planned and then
/// replanned before it runs, so the sweep goes on with `a/a/a/a` alone, which waits for its
/// folder, which waits for its own... up to the clash with `A`. What waits is planned as a
/// page of its own, the whole chain at once, and then with `A`, before the sweep ends (as the
/// engine's sync, `a_sync_plans_what_its_pages_wait_for_before_it_ends`). Before, the chain
/// grew a folder a page, and a sync ended before it reached `A`: c1 never synced.
#[test]
fn regression_a_chain_of_waits_across_pages_is_planned_before_the_sweep_ends() {
    use Action::*;
    let act = |client, action| Event::Act { client, action };
    let events = [
        act(1, CreateFolder { parent: 0, name: 8 }),
        act(1, CreateFolder { parent: 2, name: 0 }),
        act(1, CreateFolder { parent: 7, name: 0 }),
        act(0, CreateFile { parent: 0, name: 2 }),
        Event::Plan { client: 0 },
        act(1, CreateFile { parent: 2, name: 0 }),
        Event::Step { client: 0 },
        Event::Plan { client: 1 },
    ];
    for guard in [None, Some(1)] {
        if let Err(e) = run_with(2, guard, |sim| sim.with_small_pages(4), &events) {
            panic!("guard {guard:?}: {e}");
        }
    }
}

/// c1 makes folder `d` and ignores what c0 has there; c0's file `d` goes up, c1's plan renames
/// it `d (conflict 1)` on the drive (its folder made first), and meanwhile c0 renames it, tags
/// it Red and ignores `d` too. In pages of 1, c0's page of another node met the clash on the
/// drive (its folder `d`, ignored there, keeps the name) and renamed the file from the drive's
/// version, though another page plans it: the user's rename and Red were lost. Now that page
/// leaves it to its own (§6.5), and the rename and the tag stand, as planned whole.
#[test]
fn regression_a_clash_in_another_page_keeps_a_rename_and_its_tag() {
    use Action::*;
    let act = |client, action| Event::Act { client, action };
    let events = [
        act(1, CreateFolder { parent: 0, name: 5 }),
        act(1, ToggleIgnore),
        act(0, CreateFile { parent: 0, name: 5 }),
        Event::Plan { client: 0 },
        act(1, CreateFile { parent: 0, name: 0 }),
        act(1, CreateFile { parent: 0, name: 0 }),
        Event::Step { client: 0 },
        act(1, CreateFile { parent: 0, name: 0 }),
        Event::Plan { client: 1 },
        Event::Step { client: 0 },
        Event::Plan { client: 1 },
        Event::Step { client: 1 },
        act(
            0,
            Move {
                node: 0,
                parent: 0,
                name: 6,
            },
        ),
        act(0, ToggleIgnore),
        act(0, Tag { node: 0, tag: 4 }),
        act(0, CreateFile { parent: 0, name: 0 }),
    ];
    for pages in [None, Some(1)] {
        for guard in [None, Some(1)] {
            if let Err(e) = run_with(2, guard, |sim| paged(sim, pages), &events) {
                panic!("pages {pages:?}, guard {guard:?}: {e}");
            }
        }
    }
}

/// Both devices ignore `*(conflict 1)*` and make `a`: the name clash's loser takes the first
/// numbered name this device syncs, `a (conflict 2)`, as the executor's names do (§6.1). Before,
/// the reconciler took `a (conflict 1)`, which the next scan found ignored: it left the drive
/// and the other device (§10, rule 1), kept on one device only.
#[test]
fn regression_a_clash_name_is_one_this_device_syncs() {
    use Action::*;
    let mut sim = Sim::new(2).with_ignore_rules("*(conflict 1)*\n");
    let act = |client, action| Event::Act { client, action };
    sim.run(&[
        act(0, CreateFile { parent: 0, name: 0 }),
        act(1, CreateFile { parent: 0, name: 0 }),
    ]);
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    let paths = sim.server_paths();
    assert!(paths.iter().any(|p| p == "a (conflict 2)"), "{paths:?}");
    assert!(!paths.iter().any(|p| p == "a (conflict 1)"), "{paths:?}");
    for c in 0..2 {
        assert!(sim.item(c, "a (conflict 2)").is_some(), "c{c}");
    }
    // Rules are a device's own: where only one device ignores the name, whichever device
    // renames, the clash ends without loss (an item the other names so is out of this one's
    // view, still on the drive).
    for (rules_on, first) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        let mut sim = Sim::new(2)
            .without_ignore_rules()
            .with_ignore_rules_on(rules_on, "*(conflict 1)*\n");
        sim.run(&[
            act(first, CreateFile { parent: 0, name: 0 }),
            act(1 - first, CreateFile { parent: 0, name: 0 }),
            Event::Plan { client: 0 },
            Event::Plan { client: 1 },
        ]);
        assert!(sim.quiesce(30), "no convergence: rules on c{rules_on}");
        if let Err(e) = sim.check() {
            panic!("rules on c{rules_on}, c{first} first: {e}");
        }
    }
}

/// c0 moves `b/c.txt` to the top, then `b` into `d`, which c1 (an odd one) ignores. c1 moves
/// the file out of `b` and forgets `b`: nothing of it stays there. It used to detach `b` for the
/// file it held, which left it empty, and make it at the top of the drive again, for every
/// client (#356).
#[test]
fn regression_a_folder_moved_out_of_view_after_its_file_moved_out_stays_out() {
    use Action::*;
    let mut sim = Sim::new(2);
    let act = |client, action| Event::Act { client, action };
    let (a, b, c, d) = (0, 1, 3, 5); // NAMES: "a", "b", "c.txt", "d"
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[act(
        0,
        CreateFolder {
            parent: root,
            name: b,
        },
    )]);
    let folder = sim.item(0, "b").expect("b");
    let parent = sim.pick(0, folder, true).expect("b");
    sim.run(&[
        act(0, CreateFile { parent, name: c }),
        act(0, CreateFile { parent, name: a }),
    ]);
    assert!(sim.quiesce(30), "no convergence");
    assert_eq!(sim.local_paths(1), ["b", "b/a", "b/c.txt"]);

    let file = sim.item(0, "b/c.txt").expect("b/c.txt");
    let node = sim.pick(0, file, false).expect("b/c.txt");
    let root = sim.pick(0, NodeId::ROOT, true).expect("root");
    sim.run(&[
        act(
            0,
            Move {
                node,
                parent: root,
                name: c,
            },
        ),
        act(
            0,
            CreateFolder {
                parent: root,
                name: d,
            },
        ),
    ]);
    let ignored = sim.item(0, "d").expect("d");
    let node = sim.pick(0, folder, false).expect("b");
    let parent = sim.pick(0, ignored, true).expect("d");
    sim.run(&[act(
        0,
        Move {
            node,
            parent,
            name: b,
        },
    )]);
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    assert_eq!(sim.server_paths(), ["c.txt", "d", "d/b", "d/b/a"]);
    assert_eq!(sim.local_paths(1), ["c.txt"]);
}

/// A file takes the name of the folder it was in, the folder deleted, and is edited, before
/// the other client hears of any of it: there the folder, whose delete is still to run, is
/// parked for the file's new version and deleted once the old one is out of it, in one plan.
/// (The model always did; the executor didn't, which the engine's test
/// `an_edited_file_takes_the_name_of_the_folder_it_was_in` holds: this one keeps the two alike.)
#[test]
fn regression_an_edited_file_takes_the_name_of_the_folder_it_was_in() {
    use Action::*;
    let mut sim = Sim::new(2);
    let act = |sim: &mut Sim, action| sim.run(&[Event::Act { client: 0, action }]);
    let sync = |sim: &mut Sim, client| {
        sim.run(&[Event::Plan { client }]);
        sim.run(&[Event::Step { client }; 8]);
    };
    let top = |sim: &Sim| sim.pick(0, NodeId::ROOT, true).expect("the top");
    let pick = |sim: &Sim, node| sim.pick(0, node, false).expect("an item");
    let (a, b, c) = (0, 1, 3); // NAMES: "a", "b", "c.txt"
    let parent = top(&sim);
    act(&mut sim, CreateFolder { parent, name: b });
    let folder = sim.item(0, "b").expect("b");
    let parent = sim.pick(0, folder, true).expect("b");
    act(&mut sim, CreateFile { parent, name: a });
    assert!(sim.quiesce(10));
    let file = sim.item(0, "b/a").expect("b/a");
    let (node, parent) = (pick(&sim, file), top(&sim));
    act(
        &mut sim,
        Move {
            node,
            parent,
            name: c,
        },
    );
    let node = pick(&sim, folder);
    act(&mut sim, Delete { node });
    let (node, parent) = (pick(&sim, file), top(&sim));
    act(
        &mut sim,
        Move {
            node,
            parent,
            name: b,
        },
    );
    act(&mut sim, Edit { file: 0 });
    sync(&mut sim, 0);
    assert_eq!(sim.server_paths(), ["b"]);
    sync(&mut sim, 1);
    assert_eq!(sim.local_paths(1), ["b"], "in one plan");
    assert!(sim.quiesce(10));
    assert_eq!(sim.check(), Ok(()));
    assert_eq!(sim.item(1, "b"), Some(file));
}

/// c0 uploads `A` and `d`, starts ignoring `d`, and deletes `A` here. Another app then puts
/// `d` into the file `A` and `A` into the file `d`. In pages of one, `A` waited for `d`'s
/// page, and `d`'s page left `A` to its own: never planned together, c0's base kept `A` for
/// good ("base not settled"). Now what is in a node that waits for another page waits with
/// it, in one page of their own (§6.5), and `A` is forgotten: it is in what c0 leaves out
/// (seed e1c48903).
#[test]
fn regression_what_is_in_a_node_that_waits_for_another_page_is_planned_with_it() {
    use hbsync_sim::{Action::*, Event::*};
    let mut sim = Sim::new(2).with_small_pages(1);
    let made = |parent, name| Act {
        client: 0,
        action: CreateFile { parent, name },
    };
    let into = |pick, file| Act {
        client: 0,
        action: IntoFile { pick, file },
    };
    sim.run(&[
        made(12, 10),
        made(3, 5),
        made(4, 3),
        Plan { client: 0 },
        Step { client: 0 },
        Plan { client: 0 },
        Act {
            client: 0,
            action: ToggleIgnore,
        },
        Act {
            client: 0,
            action: Delete { node: 3 },
        },
        Step { client: 0 },
        into(1, 4),
        into(8, 11),
    ]);
    assert!(sim.quiesce(30), "no convergence");
    sim.check().unwrap_or_else(|e| panic!("{e}"));
}

/// A folder in Recently deleted that a live folder in it brings back comes back where the
/// client has it, and keeps the folder it is in there (filesync #626, the property's case as
/// proptest shrank it). c0 makes `b/a/c.txt` and `b/a/c.txt/a`; a newer client moves `c.txt`
/// into the folder no client reads, a delete of it stops before what is in it (`c.txt` in
/// Recently deleted, `c.txt/a` live), `b/a` goes to Recently deleted, and `b` is moved into
/// the folder no client reads. c0 keeps all four as they are, waiting under `b`: `c.txt`
/// comes back in `b/a`, where c0 has it, not where the drive had it last, so `b/a` stays for
/// it. The oracle went by the drive's last place and wanted `b/a` gone on c0.
#[test]
fn what_waits_in_a_folder_brought_back_keeps_the_folder_it_is_in_here() {
    use super::act;
    use Action::*;
    let (plan, step) = (Event::Plan { client: 0 }, Event::Step { client: 0 });
    let events = [
        act(0, Restore { node: 0 }),
        act(0, CreateFile { parent: 8, name: 2 }),
        act(1, Delete { node: 4 }),
        act(0, CreateFolder { parent: 1, name: 3 }),
        act(0, Delete { node: 2 }),
        act(0, Restore { node: 0 }),
        plan,
        act(0, Delete { node: 12 }),
        step,
        act(
            0,
            CreateFolder {
                parent: 14,
                name: 0,
            },
        ),
        act(1, Delete { node: 0 }),
        act(0, IntoNewer { pick: 0, folder: 0 }),
        act(0, DeleteStopped { pick: 0, done: 7 }),
        plan,
        act(0, Restore { node: 11 }),
        act(0, IntoNewer { pick: 1, folder: 0 }),
        step,
        act(0, DeleteStopped { pick: 4, done: 0 }),
        step,
        act(0, Tag { node: 0, tag: 0 }),
        act(0, DeleteStopped { pick: 1, done: 0 }),
        step,
    ];
    let mut sim = with_a_tree_and_a_newer_folder(Sim::new(3));
    sim.run(&events);
    assert!(sim.quiesce(30), "no convergence");
    if let Err(e) = sim.check() {
        panic!("{e}");
    }
    assert_eq!(
        sim.local_paths(0),
        ["A", "b", "b/a", "b/a/c.txt", "b/a/c.txt/a"],
        "c0 keeps what waits, and the folders it is in here"
    );
    // On the drive as before, by node (none of them has a path there): nothing of it is
    // written meanwhile.
    let node = |path| sim.item(0, path).expect(path);
    assert!(sim.is_removed(node("b/a")), "b/a stays in Recently deleted");
    assert!(sim.is_removed(node("b/a/c.txt")), "and so does c.txt");
    assert!(
        !sim.is_removed(node("b/a/c.txt/a")),
        "what is in it is live"
    );
    assert_eq!(sim.server_paths(), ["A"]);
}

/// A file synced on both clients that waits for a folder no client reads (a newer client moved
/// it there) still holds its name on each, till the wait ends. c1 deletes its copy and makes
/// another `c.txt`, which goes up under that name: on c0 it is left out (the old file is on
/// the name), not put onto it and not renamed on the drive. Before, it was planned onto the
/// name at every sync and refused by the disk: the clients never settled.
#[test]
fn what_waits_holds_its_name_and_a_newcomer_is_left_out() {
    use super::{act, settle, top};
    use Action::*;
    let mut sim = Sim::new(2);
    let parent = top(&sim, 0);
    sim.run(&[act(0, CreateFile { parent, name: 3 })]);
    settle(&mut sim);
    let old = sim.item(1, "c.txt").expect("c.txt");
    sim.run(&[act(1, NewerFolder { name: 1 })]);
    let (pick, folder) = sim.newer_move_picks(old, "b").expect("on the drive");
    sim.run(&[act(1, IntoNewer { pick, folder })]);
    settle(&mut sim);
    let node = sim.pick(1, old, false).expect("on c1");
    sim.run(&[act(1, Delete { node })]);
    let parent = top(&sim, 1);
    sim.run(&[
        act(1, CreateFile { parent, name: 3 }),
        Event::Plan { client: 1 },
    ]);
    while !sim.planned(1).is_empty() {
        sim.run(&[Event::Step { client: 1 }]);
    }
    let new = sim.item(1, "c.txt").expect("the new c.txt");
    let sent = sim.drive_version(new);
    assert!(sent.is_some(), "c1's c.txt went up");
    settle(&mut sim);
    assert_eq!(sim.server_paths(), ["b", "b/a", "b/c.txt", "c.txt"]);
    assert_eq!(sim.drive_version(new), sent, "not renamed on the drive");
    assert_eq!(sim.local_paths(0), ["c.txt"]);
    assert_eq!(
        sim.item(0, "c.txt"),
        Some(old),
        "c0 keeps the old file on the name"
    );
    assert_eq!(
        sim.local_hash(0, old),
        sim.drive_hash(old),
        "with its old bytes"
    );
    assert_eq!(sim.local_paths(1), ["c.txt"]);
    assert_eq!(sim.item(1, "c.txt"), Some(new));
}

/// [`what_waits_holds_its_name_and_a_newcomer_is_left_out`] where the name comes to a file
/// both clients had: c1 renames `a` to `c.txt` (once its own waiting copy is gone). On c0 it
/// stays `a` meanwhile, and the drive keeps the rename as c1 made it.
#[test]
fn what_waits_holds_its_name_and_one_renamed_to_it_stays_as_it_was() {
    use super::{act, settle, top};
    use Action::*;
    let mut sim = Sim::new(2);
    let parent = top(&sim, 0);
    sim.run(&[
        act(0, CreateFile { parent, name: 3 }),
        act(0, CreateFile { parent, name: 0 }),
    ]);
    settle(&mut sim);
    let (old, a) = (
        sim.item(1, "c.txt").expect("c.txt"),
        sim.item(1, "a").expect("a"),
    );
    sim.run(&[act(1, NewerFolder { name: 1 })]);
    let (pick, folder) = sim.newer_move_picks(old, "b").expect("on the drive");
    sim.run(&[act(1, IntoNewer { pick, folder })]);
    settle(&mut sim);
    let node = sim.pick(1, old, false).expect("on c1");
    sim.run(&[act(1, Delete { node })]);
    let (node, parent) = (sim.pick(1, a, false).expect("a"), top(&sim, 1));
    sim.run(&[
        act(
            1,
            Move {
                node,
                parent,
                name: 3,
            },
        ),
        Event::Plan { client: 1 },
    ]);
    while !sim.planned(1).is_empty() {
        sim.run(&[Event::Step { client: 1 }]);
    }
    let renamed = sim.drive_version(a);
    settle(&mut sim);
    assert_eq!(sim.server_paths(), ["b", "b/a", "b/c.txt", "c.txt"]);
    assert_eq!(
        sim.drive_version(a),
        renamed,
        "not renamed again on the drive"
    );
    assert_eq!(sim.local_paths(0), ["a", "c.txt"]);
    assert_eq!(sim.item(0, "a"), Some(a), "a stays as it was on c0");
    assert_eq!(sim.item(0, "c.txt"), Some(old));
    assert_eq!(sim.local_paths(1), ["c.txt"]);
    assert_eq!(sim.item(1, "c.txt"), Some(a));
}

/// A file edited on two computers, the first edit on the drive, then moved there into a
/// folder no client reads: the second computer's file waits as it is, its edit in it, and no
/// conflict copy is made meanwhile. (Its copy was sent at every sync, with no item here to
/// send it from: the fork of what waits wasn't undone.)
#[test]
fn a_file_edited_on_both_sides_that_waits_makes_no_copy_meanwhile() {
    use super::{act, settle, top};
    use Action::*;
    let mut sim = Sim::new(2);
    let parent = top(&sim, 0);
    sim.run(&[act(0, CreateFile { parent, name: 3 })]);
    settle(&mut sim);
    let f = sim.item(1, "c.txt").expect("on c1");
    let file = sim.file_pick(0, f).expect("on c0");
    sim.run(&[act(0, Edit { file }), Event::Plan { client: 0 }]);
    while !sim.planned(0).is_empty() {
        sim.run(&[Event::Step { client: 0 }]);
    }
    let file = sim.file_pick(1, f).expect("on c1");
    sim.run(&[act(1, Edit { file }), act(1, NewerFolder { name: 1 })]);
    let (pick, folder) = sim.newer_move_picks(f, "b").expect("on the drive");
    sim.run(&[act(1, IntoNewer { pick, folder })]);
    let moved_at = sim.drive_version(f);
    settle(&mut sim);
    assert_eq!(sim.server_paths(), ["b", "b/a", "b/c.txt"]);
    assert_eq!(sim.drive_version(f), moved_at, "not written in place");
    assert_eq!(sim.local_paths(1), ["c.txt"]);
    assert_ne!(sim.local_hash(1, f), sim.drive_hash(f), "its edit is in it");
}

/// A file made on one computer where another's is on the drive already goes up under a
/// numbered name; the run ends before it is renamed here, so it has no base yet. A newer
/// client moves it into a folder no client reads (it waits here), and the folder it is in
/// here is deleted on the other computer. That folder stays here, the file in it: an item
/// with no base isn't one a device unlinks. (The drive holding its bytes, it went with the
/// folder's delete: found by the simulator, every client editing.)
#[test]
fn what_was_made_here_and_waits_keeps_its_folder() {
    use super::{act, add_to, settle, top};
    use Action::*;
    let mut sim = Sim::new(2);
    let parent = top(&sim, 0);
    sim.run(&[act(0, CreateFolder { parent, name: 1 })]);
    settle(&mut sim);
    let b = sim.item(0, "b").expect("b");
    add_to(&mut sim, 0, "b", 3);
    sim.run(&[Event::Plan { client: 0 }]);
    while !sim.planned(0).is_empty() {
        sim.run(&[Event::Step { client: 0 }]);
    }
    add_to(&mut sim, 1, "b", 3);
    sim.run(&[Event::Plan { client: 1 }, Event::Step { client: 1 }]);
    let y = sim.item(1, "b/c.txt").expect("c1's own");
    sim.run(&[act(1, NewerFolder { name: 0 })]);
    let (pick, folder) = sim.newer_move_picks(y, "a").expect("on the drive");
    let node = sim.pick(0, b, false).expect("on c0");
    sim.run(&[
        act(1, IntoNewer { pick, folder }),
        act(0, Delete { node }),
        Event::Plan { client: 0 },
    ]);
    while !sim.planned(0).is_empty() {
        sim.run(&[Event::Step { client: 0 }]);
    }
    settle(&mut sim);
    assert_eq!(sim.local_paths(1), ["b", "b/c.txt"]);
    assert!(sim.local_paths(0).is_empty(), "{:?}", sim.local_paths(0));
}
