//! The process lists' passes over process levels 3, 2 and 1 (the low, middle-low and middle-high
//! process actors), which `ProcessLists::UpdateProcessLists` runs on the main thread under the
//! process lock. Each walks its level of the process array (the lists' +4), updates the actors that
//! are due by the game hour, and collects the actors that left the level, which it then removes from
//! the level ([`array::remove_actor`]).

use super::array;
use super::FAMILY;
use crate::scene;
use crate::{dispatch, multibound};
use engine_core::ptr::Ptr;
use engine_core::typed::leaf;
use engine_core::x87::x87_quiet_bits;
use engine_core::{args, typed_call, Engine};

/// The byte that, when set, skips the per-level updates (`011e0e34`).
const UPDATES_DISABLED: u32 = 0x011e_0e34;
/// The game calendar, which `Calendar::GetHour` (`00867da0`, by address) is called on.
const CALENDAR: u32 = 0x011d_e7b8;
const GET_HOUR: u32 = 0x0086_7da0;
/// The lock (`011f11a0`) the dispatch family's `0040fbf0` enters and `0040fba0` leaves around a
/// process change.
const PROCESS_LOCK: u32 = 0x011f_11a0;
/// The low pass's saved index (`011e0e30`), its time budget setting (`011e0e64`, milliseconds) and
/// the counter's frequency (`011e0e20`, eight bytes).
const SAVED_INDEX: u32 = 0x011e_0e30;
const BUDGET_SETTING: u32 = 0x011e_0e64;
const FREQUENCY: u32 = 0x011e_0e20;
/// `QueryPerformanceCounter` (the import).
const QUERY_COUNTER: u32 = 0x00fd_f0a0;
/// The exe's double constants the hour tests compare with: 1.0 hour for the low pass (`01012070`),
/// 0.3 for the middle-low (`010290d0`), 0.15 for the middle-high (`01070c80`).
const ONE_HOUR: u32 = 0x0101_2070;
const MIDDLE_LOW_INTERVAL: u32 = 0x0102_90d0;
const MIDDLE_HIGH_INTERVAL: u32 = 0x0107_0c80;
/// Field offsets and form flags read directly in [`update_low`]'s fast loop.
const ARRAY_ITEMS_OFFSET: u32 = 0x04;
const FORM_FLAGS_OFFSET: u32 = 0x08;
const ACTOR_PROCESS_OFFSET: u32 = 0x68;
const ACTOR_BYTE_87_WORD_OFFSET: u32 = 0x84;
const ACTOR_BYTE_87_OFFSET: u32 = 0x87;
const PROCESS_HOUR_LAST_OFFSET: u32 = 0x20;
const PROCESS_LEVEL_OFFSET: u32 = 0x28;
const FORM_FLAG_20: u32 = 0x20;
const FORM_FLAG_800: u32 = 0x800;
const FORM_FLAG_200000: u32 = 0x0020_0000;
const PROCESS_LEVEL_LOW: u32 = 3;

/// A `double` constant of the exe.
fn double_at(e: &Engine, address: u32) -> f64 {
    f64::from_bits(e.mem.u64(address))
}

/// The process object of an actor (`008d8520`: the word at +0x68).
fn process_of(e: &mut Engine, actor: u32) -> u32 {
    typed_call!(leaf::FAMILY, 0x008d_8520, leaf::word_at_68(e, actor))
}

/// `Calendar::GetHour` (by address), as the exe stores it: a float.
fn game_hour(e: &mut Engine) -> f32 {
    e.call(GET_HOUR, &args![CALENDAR]).f32()
}

// Typed from 007df1f0
/// `thiscall(process)`: the float at +0x20 (`fHourLastProcessed`, Xbox PDB, of a `LowProcess`), in
/// `ST0` by `FLD`, which quiets a signalling NaN. A plain field getter: it reads that word of any
/// object.
pub fn hour_last_processed(e: &mut Engine, this: Ptr) -> f32 {
    f32::from_bits(x87_quiet_bits(e.mem.u32(this.addr().wrapping_add(0x20))))
}

/// The process lock's enter and leave (the dispatch family's).
fn lock(e: &mut Engine) {
    typed_call!(
        dispatch::FAMILY,
        0x0040_fbf0,
        dispatch::refs::lock(e, Ptr::new(PROCESS_LOCK), 0u32)
    );
}

fn unlock(e: &mut Engine) {
    typed_call!(
        dispatch::FAMILY,
        0x0040_fba0,
        dispatch::refs::unlock(e, Ptr::new(PROCESS_LOCK))
    );
}

/// Makes the 8-byte actor list the passes collect actors in: `00401000(8)`, then the constructor
/// `0096a2d0` when the allocation succeeded (0 otherwise).
fn new_actor_list(e: &mut Engine) -> u32 {
    let block = e.call(0x0040_1000, &args![8u32]).u32();
    if block != 0 {
        e.call(0x0096_a2d0, &args![block]).u32()
    } else {
        0
    }
}

/// The actor of a list node, when the node is not null and holds one (`006815c0` gives the node's
/// element; the exe asks it twice, for the test and for the actor, and so does this: the leaf is
/// inline).
fn node_actor(e: &mut Engine, node: u32) -> Option<u32> {
    if node == 0 {
        return None;
    }
    let element = typed_call!(leaf::FAMILY, 0x0068_15c0, leaf::same_word(e, node));
    if e.mem.u32(element) == 0 {
        return None;
    }
    let element = typed_call!(leaf::FAMILY, 0x0068_15c0, leaf::same_word(e, node));
    Some(e.mem.u32(element))
}

/// Under the process lock, deletes the actor's process object (its vtable slot 0 with 1) and clears
/// it (`00407800(actor, 0)`).
fn drop_process(e: &mut Engine, actor: u32) {
    lock(e);
    let process = process_of(e, actor);
    if process != 0 {
        e.vcall(process, 0, &args![1u32]);
    }
    e.call(0x0040_7800, &args![actor, 0u32]);
    unlock(e);
}

/// The tail the three passes share: every actor collected in `list` is removed from process level
/// `level` ([`array::remove_actor`]); an actor with form flag 0x800 (`00440da0`) loses its process
/// object; the list is then emptied (`00470470`) and deleted (`004702f0(list, 1)`, when not null).
/// With `use_slot_2ec` (the middle-high pass), an actor whose vtable slot `0x2ec` answers true
/// instead gets its own vtable slot `0x10` with 1 under the lock.
fn remove_collected(e: &mut Engine, this: Ptr, list: u32, level: u32, use_slot_2ec: bool) {
    let array_at = Ptr::new(this.addr().wrapping_add(4));
    let mut node = list;
    while let Some(actor) = node_actor(e, node) {
        typed_call!(
            FAMILY,
            0x0096_aaf0,
            array::remove_actor(e, array_at, actor, level as i32)
        );
        if use_slot_2ec && e.vcall(actor, 0x2ec, &args![]).bool() {
            lock(e);
            if actor != 0 {
                e.vcall(actor, 0x10, &args![1u32]);
            }
            unlock(e);
        } else if typed_call!(leaf::FAMILY, 0x0044_0da0, leaf::form_flag_800(e, actor)) {
            drop_process(e, actor);
        }
        node = typed_call!(leaf::FAMILY, 0x0072_6070, leaf::word_at_4(e, node));
    }
    typed_call!(
        scene::FAMILY,
        0x0047_0470,
        scene::containers::list_clear(e, Ptr::new(list))
    );
    if list != 0 {
        typed_call!(
            scene::FAMILY,
            0x0047_02f0,
            scene::containers::list_delete(e, Ptr::new(list), 1u32)
        );
    }
}

/// The update of an actor whose process says it may run (`process` vtable slot `0x1ec`): the
/// actor's vtable slot `0x25c` with `time` (through the x87, which quiets a signalling NaN), its
/// script (`TESObjectREFR::RunScript`, `00565870`) when `Script::GetProcessScripts` (`005ac740`) is
/// true, and its vtable slot `0x100` asked. When that is true the exe reads the character's word
/// +0x108 (`004f8960`, the dispatch family's plain getter) into a flag it never reads: left out.
fn run_actor_update(e: &mut Engine, actor: u32, process: u32, time: f32) {
    if !e.vcall(process, 0x1ec, &args![]).bool() {
        return;
    }
    e.vcall(actor, 0x25c, &args![x87_quiet_bits(time.to_bits())]);
    if e.call(0x005a_c740, &args![]).bool() {
        e.call(0x0056_5870, &args![actor]);
    }
    if actor != 0 {
        e.vcall(actor, 0x100, &args![]);
    }
}

/// `LowProcess::ComputeLastTimeProcessed` (`00907650`, the dispatch family's) on a process.
fn compute_last_time_processed(e: &mut Engine, process: u32) {
    typed_call!(
        dispatch::FAMILY,
        0x0090_7650,
        dispatch::refs::compute_last_time_processed(e, Ptr::new(process))
    );
}

/// The actor at `index` of the process array (the lists' +4; `00968670`, the dispatch family's
/// array item).
fn actor_at(e: &mut Engine, this: Ptr, index: u32) -> u32 {
    let array_at = Ptr::new(this.addr().wrapping_add(4));
    typed_call!(
        dispatch::FAMILY,
        0x0096_8670,
        dispatch::refs::array_item(e, array_at, index)
    )
}

/// A level's first and end indexes.
fn level_range(e: &mut Engine, this: Ptr, level: u32) -> (u32, u32) {
    let array_at = Ptr::new(this.addr().wrapping_add(4));
    let begin = typed_call!(FAMILY, 0x005d_e0f0, array::level_head(e, array_at, level));
    let end = typed_call!(FAMILY, 0x005b_e5c0, array::level_tail(e, array_at, level));
    (begin, end)
}

// Typed from 0096b050
/// The pass over process level 3 (`thiscall(lists, time, all)`, `RET 8`). It runs from the index
/// saved at `011e0e30` (reset to the level's first index when 0 or at or past the level's end) to
/// the level's end, saving the next index after each actor. Unless `all` (its low byte) is set,
/// every fifth index checks the time budget: the deadline is `QueryPerformanceCounter` plus
/// `budget * frequency / 1000` (the exe's `__allmul` and `__alldiv`, signed 64-bit) with the budget
/// the word `0043d4d0(011e0e64)` points to and the frequency at `011e0e20`; past it the loop stops.
/// An actor with a process object and without form flag 0x200000 is collected for removal when it
/// has form flag 0x800 or 0x20 or its process level (`0045cd60`) is not 3; otherwise, unless updates
/// are disabled (`011e0e34`), an actor without the byte at +0x87 and one whose last processed hour
/// is -1 get `LowProcess::ComputeLastTimeProcessed` (`00907650`) on the process; the others update
/// when the hours passed since (a float) are at least 1.0, negative, or `time` is not 0. The
/// collected actors leave level 3.
pub fn update_low(e: &mut Engine, this: Ptr, time: f32, all: u32) {
    let list = new_actor_list(e);
    let deadline = e.with_stack(8, |e, counter| {
        e.call(QUERY_COUNTER, &args![counter]);
        let start = e.mem.u64(counter.addr());
        let budget_slot = typed_call!(
            multibound::FAMILY,
            0x0043_d4d0,
            multibound::getters::setting_value(e, Ptr::new(BUDGET_SETTING))
        );
        let budget = i64::from(e.mem.u32(budget_slot));
        let frequency = e.mem.u64(FREQUENCY) as i64;
        let ticks = budget.wrapping_mul(frequency).wrapping_div(1000);
        (ticks as u64).wrapping_add(start)
    });
    let array_at = Ptr::new(this.addr().wrapping_add(4));
    let end = typed_call!(FAMILY, 0x005b_e5c0, array::level_tail(e, array_at, 3));
    let saved = e.mem.u32(SAVED_INDEX);
    if saved == 0 || saved >= end {
        let first = typed_call!(FAMILY, 0x005d_e0f0, array::level_head(e, array_at, 3));
        e.mem.set_u32(SAVED_INDEX, first);
    }
    let hour = game_hour(e);
    let mut index = e.mem.u32(SAVED_INDEX);
    let fast_direct = !e.typed_noting_direct()
        && e.slice_hook.is_none()
        && e.typed_direct(dispatch::FAMILY, 0x0096_8670)
        && e.typed_direct(leaf::FAMILY, 0x0087_7a30)
        && e.typed_direct(leaf::FAMILY, 0x008d_8520)
        && e.typed_direct(leaf::FAMILY, 0x0057_6d30)
        && e.typed_direct(leaf::FAMILY, 0x0044_0da0)
        && e.typed_direct(leaf::FAMILY, 0x0044_0d80)
        && e.typed_direct(leaf::FAMILY, 0x0045_cd60)
        && e.typed_direct(leaf::FAMILY, 0x0043_7bb0)
        && e.typed_direct(FAMILY, 0x007d_f1f0);
    let array_items_ptr = array_at.addr().wrapping_add(ARRAY_ITEMS_OFFSET);
    e.with_stack(0xc, |e, locals| {
        let actor_slot = locals.addr();
        let now = actor_slot + 4;
        if fast_direct {
            let one_hour = double_at(e, ONE_HOUR);
            let mut items_base = e.mem.u32(array_items_ptr);
            while index < end {
                let actor = e.mem.u32(items_base.wrapping_add(index.wrapping_mul(4)));
                let mut out_of_time = false;
                if all & 0xff == 0 && index % 5 == 0 {
                    e.mem.set_u32(actor_slot, actor);
                    e.call(QUERY_COUNTER, &args![now]);
                    out_of_time = e.mem.u64(now) as i64 >= deadline as i64;
                }
                if actor != 0 {
                    let (flags, process, byte_87) = if let Some(asp) = e.mem.span(actor) {
                        (
                            asp.u32(FORM_FLAGS_OFFSET),
                            asp.u32(ACTOR_PROCESS_OFFSET),
                            asp.u32(ACTOR_BYTE_87_WORD_OFFSET).to_le_bytes()[3],
                        )
                    } else {
                        (
                            e.mem.u32(actor.wrapping_add(FORM_FLAGS_OFFSET)),
                            e.mem.u32(actor.wrapping_add(ACTOR_PROCESS_OFFSET)),
                            e.mem.u8(actor.wrapping_add(ACTOR_BYTE_87_OFFSET)),
                        )
                    };
                    if process != 0 && (flags & FORM_FLAG_200000) == 0 {
                        let (proc_level, last_bits) = if let Some(psp) = e.mem.span(process) {
                            (
                                psp.u32(PROCESS_LEVEL_OFFSET),
                                psp.u32(PROCESS_HOUR_LAST_OFFSET),
                            )
                        } else {
                            (
                                e.mem.u32(process.wrapping_add(PROCESS_LEVEL_OFFSET)),
                                e.mem.u32(process.wrapping_add(PROCESS_HOUR_LAST_OFFSET)),
                            )
                        };
                        if (flags & (FORM_FLAG_800 | FORM_FLAG_20)) != 0
                            || proc_level != PROCESS_LEVEL_LOW
                        {
                            e.mem.set_u32(actor_slot, actor);
                            e.mem.set_u32(SAVED_INDEX, index);
                            e.call(0x005a_e3d0, &args![list, actor_slot]);
                            items_base = e.mem.u32(array_items_ptr);
                        } else if e.mem.u8(UPDATES_DISABLED) == 0 {
                            let last = f32::from_bits(x87_quiet_bits(last_bits));
                            if byte_87 == 0 || f64::from(last) == -1.0 {
                                e.mem.set_u32(actor_slot, actor);
                                e.mem.set_u32(SAVED_INDEX, index);
                                compute_last_time_processed(e, process);
                                items_base = e.mem.u32(array_items_ptr);
                            } else {
                                let passed = hour - last;
                                if f64::from(passed) >= one_hour || passed < 0.0 || time != 0.0 {
                                    e.mem.set_u32(actor_slot, actor);
                                    e.mem.set_u32(SAVED_INDEX, index);
                                    run_actor_update(e, actor, process, time);
                                    items_base = e.mem.u32(array_items_ptr);
                                }
                            }
                        }
                    }
                }
                index = index.wrapping_add(1);
                if out_of_time {
                    break;
                }
            }
            e.mem.set_u32(SAVED_INDEX, index);
        } else {
            while index < end {
                let actor = actor_at(e, this, index);
                e.mem.set_u32(actor_slot, actor);
                let mut out_of_time = false;
                if all & 0xff == 0 && index % 5 == 0 {
                    e.call(QUERY_COUNTER, &args![now]);
                    out_of_time = e.mem.u64(now) as i64 >= deadline as i64;
                }
                if actor != 0 {
                    low_actor(e, actor, actor_slot, list, hour, time);
                }
                index = index.wrapping_add(1);
                e.mem.set_u32(SAVED_INDEX, index);
                if out_of_time {
                    break;
                }
            }
        }
    });
    remove_collected(e, this, list, 3, false);
}

/// One actor of [`update_low`]'s loop (the actor is also in the word at `actor_slot`).
fn low_actor(e: &mut Engine, actor: u32, actor_slot: u32, list: u32, hour: f32, time: f32) {
    let process = process_of(e, actor);
    if process == 0 || typed_call!(leaf::FAMILY, 0x0057_6d30, leaf::form_flag_200000(e, actor)) {
        return;
    }
    if typed_call!(leaf::FAMILY, 0x0044_0da0, leaf::form_flag_800(e, actor))
        || typed_call!(leaf::FAMILY, 0x0044_0d80, leaf::form_flag_20(e, actor))
        || typed_call!(leaf::FAMILY, 0x0045_cd60, leaf::word_at_28(e, process)) != 3
    {
        e.call(0x005a_e3d0, &args![list, actor_slot]);
        return;
    }
    if e.mem.u8(UPDATES_DISABLED) != 0 {
        return;
    }
    if typed_call!(leaf::FAMILY, 0x0043_7bb0, leaf::byte_at_87(e, actor)) == 0 {
        compute_last_time_processed(e, process);
        return;
    }
    let last = typed_call!(
        FAMILY,
        0x007d_f1f0,
        hour_last_processed(e, Ptr::new(process))
    );
    if f64::from(last) == -1.0 {
        compute_last_time_processed(e, process);
        return;
    }
    // `FSUB` at the main thread's 24-bit precision, stored as a float; `FCOMP` with the doubles.
    let passed = hour - last;
    if f64::from(passed) >= double_at(e, ONE_HOUR) || passed < 0.0 || time != 0.0 {
        run_actor_update(e, actor, process, time);
    }
}

/// The hour test of the middle-low and middle-high passes once both hours are read (floats): -1 as
/// the last hour runs `0092f190` on the actor; otherwise the actor updates (with a fresh process
/// read) when `hour - last` is at least the double at `interval`, the hour is before the last one,
/// or `time` is not 0.
fn timed_update(e: &mut Engine, actor: u32, time: f32, interval: u32, last: f32, hour: f32) {
    if f64::from(last) == -1.0 {
        e.call(0x0092_f190, &args![actor]);
        return;
    }
    if f64::from(hour - last) >= double_at(e, interval) || hour < last || time != 0.0 {
        let process = process_of(e, actor);
        run_actor_update(e, actor, process, time);
    }
}

/// Whether an actor of the middle passes left its level: form flag 0x800 or 0x20, or a process type
/// (`MobileObject::GetCurrentProcessType`, `00931850`, by address) other than `level`.
fn left_level(e: &mut Engine, actor: u32, level: u32) -> bool {
    typed_call!(leaf::FAMILY, 0x0044_0da0, leaf::form_flag_800(e, actor))
        || typed_call!(leaf::FAMILY, 0x0044_0d80, leaf::form_flag_20(e, actor))
        || e.call(0x0093_1850, &args![actor]).u32() != level
}

// Typed from 0096b470
/// The pass over process level 2 (`thiscall(lists, time, unused)`, `RET 8`). For each actor of the
/// level (not null, without form flag 0x200000): collected for removal when it left the level;
/// otherwise, unless updates are disabled, a character (vtable slot `0x100`) without the byte at
/// +0x87 and without `00493bb0` gets its process's vtable slot `0x28`; the others take the hour test
/// with 0.3 hour. The collected actors leave level 2.
pub fn update_middle_low(e: &mut Engine, this: Ptr, time: f32, _unused: u32) {
    let list = new_actor_list(e);
    let (begin, end) = level_range(e, this, 2);
    e.with_stack(4, |e, actor_slot| {
        let actor_slot = actor_slot.addr();
        for index in begin..end {
            let actor = actor_at(e, this, index);
            e.mem.set_u32(actor_slot, actor);
            if actor != 0
                && !typed_call!(leaf::FAMILY, 0x0057_6d30, leaf::form_flag_200000(e, actor))
            {
                middle_low_actor(e, actor, actor_slot, list, time);
            }
        }
    });
    remove_collected(e, this, list, 2, false);
}

/// One actor of [`update_middle_low`]'s loop.
fn middle_low_actor(e: &mut Engine, actor: u32, actor_slot: u32, list: u32, time: f32) {
    let character = e.vcall(actor, 0x100, &args![]).bool();
    if left_level(e, actor, 2) {
        e.call(0x005a_e3d0, &args![list, actor_slot]);
        return;
    }
    if e.mem.u8(UPDATES_DISABLED) != 0 {
        return;
    }
    if typed_call!(leaf::FAMILY, 0x0043_7bb0, leaf::byte_at_87(e, actor)) == 0
        && character
        && typed_call!(
            crate::ai_queries::FAMILY,
            0x0049_3bb0,
            crate::ai_queries::queries::byte_at_104(e, actor)
        ) == 0
    {
        let process = process_of(e, actor);
        e.vcall(process, 0x28, &args![]);
        return;
    }
    let process = process_of(e, actor);
    let last = typed_call!(
        FAMILY,
        0x007d_f1f0,
        hour_last_processed(e, Ptr::new(process))
    );
    let hour = game_hour(e);
    timed_update(e, actor, time, MIDDLE_LOW_INTERVAL, last, hour);
}

// Typed from 0096b810
/// The pass over process level 1 (`thiscall(lists, time, unused)`, `RET 8`). For each actor of the
/// level (not null, without form flag 0x200000): collected for removal when it left the level;
/// otherwise, unless updates are disabled, the last processed hour and the game hour are read, the
/// actor's vtable slot `0x100` is asked (its answer is not used), and the hour test runs with 0.15
/// hour. The collected actors leave level 1; one whose vtable slot `0x2ec` is true gets its slot
/// `0x10` with 1 under the lock instead of losing its process.
pub fn update_middle_high(e: &mut Engine, this: Ptr, time: f32, _unused: u32) {
    let list = new_actor_list(e);
    let (begin, end) = level_range(e, this, 1);
    e.with_stack(4, |e, actor_slot| {
        let actor_slot = actor_slot.addr();
        for index in begin..end {
            let actor = actor_at(e, this, index);
            e.mem.set_u32(actor_slot, actor);
            if actor == 0
                || typed_call!(leaf::FAMILY, 0x0057_6d30, leaf::form_flag_200000(e, actor))
            {
                continue;
            }
            if left_level(e, actor, 1) {
                e.call(0x005a_e3d0, &args![list, actor_slot]);
            } else if e.mem.u8(UPDATES_DISABLED) == 0 {
                let process = process_of(e, actor);
                let last = typed_call!(
                    FAMILY,
                    0x007d_f1f0,
                    hour_last_processed(e, Ptr::new(process))
                );
                let hour = game_hour(e);
                e.vcall(actor, 0x100, &args![]);
                timed_update(e, actor, time, MIDDLE_HIGH_INTERVAL, last, hour);
            }
        }
    });
    remove_collected(e, this, list, 1, true);
}

#[cfg(test)]
mod fast_path_tests {
    use super::*;
    use crate::fast_test_support::{fallback_engine, record_slice_steps};
    use engine_core::abi::Ret;
    use std::cell::RefCell;

    thread_local! {
        static EVENTS: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
        static TICKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn ret_u32(eax: u32) -> Ret {
        Ret {
            eax,
            ..Ret::default()
        }
    }
    fn stub_new(e: &mut Engine, a: &[u32]) -> Ret {
        ret_u32(e.mem.alloc(a[0].max(8)))
    }
    fn stub_list_ctor(_: &mut Engine, a: &[u32]) -> Ret {
        ret_u32(a[0])
    }
    fn stub_qpc(e: &mut Engine, a: &[u32]) -> Ret {
        let now = TICKS.with(|t| {
            let v = t.get();
            t.set(v + 500);
            v
        });
        e.mem.set_u64(a[0], now);
        ret_u32(1)
    }
    fn stub_get_hour(_: &mut Engine, _: &[u32]) -> Ret {
        Ret {
            st0: 10.0,
            ..Ret::default()
        }
    }
    fn stub_list_push(e: &mut Engine, a: &[u32]) -> Ret {
        let actor = e.mem.u32(a[1]);
        EVENTS.with(|ev| ev.borrow_mut().push((0x005a_e3d0, actor)));
        Ret::default()
    }
    fn stub_scripts_on(_: &mut Engine, _: &[u32]) -> Ret {
        ret_u32(1)
    }
    fn stub_run_script(_: &mut Engine, a: &[u32]) -> Ret {
        EVENTS.with(|ev| ev.borrow_mut().push((0x0056_5870, a[0])));
        Ret::default()
    }
    fn stub_may_run(_: &mut Engine, _: &[u32]) -> Ret {
        ret_u32(1)
    }
    fn stub_actor_update(_: &mut Engine, a: &[u32]) -> Ret {
        EVENTS.with(|ev| ev.borrow_mut().push((0x25c, a[0])));
        Ret::default()
    }
    fn stub_actor_100(_: &mut Engine, a: &[u32]) -> Ret {
        EVENTS.with(|ev| ev.borrow_mut().push((0x100, a[0])));
        Ret::default()
    }

    fn setup_fixture(e: &mut Engine, updates_disabled: u8, budget_ms: u32) -> (Ptr, Vec<u32>) {
        e.mem.map(0x0101_0000, 0x1_0000);
        e.mem.map(0x011a_0000, 0x1_0000);
        e.mem.map(0x011d_0000, 0x3_0000);
        e.mem.set_u64(ONE_HOUR, 1.0f64.to_bits());
        e.mem.set_u64(FREQUENCY, 1_000);
        e.mem.set_u32(BUDGET_SETTING + 4, budget_ms);
        e.mem.set_u8(UPDATES_DISABLED, updates_disabled);
        e.mem.set_u32(SAVED_INDEX, 0);

        e.register(0x0040_1000, stub_new);
        e.register(0x0096_a2d0, stub_list_ctor);
        e.register(QUERY_COUNTER, stub_qpc);
        e.register(GET_HOUR, stub_get_hour);
        e.register(0x005a_e3d0, stub_list_push);
        e.register(0x005a_c740, stub_scripts_on);
        e.register(0x0056_5870, stub_run_script);

        let proc_vt = e.mem.alloc(0x200);
        let actor_vt = e.mem.alloc(0x300);
        e.register(0x0400_6100, stub_may_run);
        e.register(0x0400_6104, stub_actor_update);
        e.register(0x0400_6108, stub_actor_100);
        e.mem.set_u32(proc_vt + 0x1ec, 0x0400_6100);
        e.mem.set_u32(actor_vt + 0x25c, 0x0400_6104);
        e.mem.set_u32(actor_vt + 0x100, 0x0400_6108);

        let make_actor = |e: &mut Engine, flags: u32, byte_87: u8, proc: Option<(u32, f32)>| {
            let actor = e.mem.alloc(0x90);
            e.mem.set_u32(actor, actor_vt);
            e.mem.set_u32(actor + FORM_FLAGS_OFFSET, flags);
            e.mem.set_u8(actor + ACTOR_BYTE_87_OFFSET, byte_87);
            if let Some((level, last_hour)) = proc {
                let p = e.mem.alloc(0x40);
                e.mem.set_u32(p, proc_vt);
                e.mem.set_u32(p + PROCESS_LEVEL_OFFSET, level);
                e.mem.set_f32(p + PROCESS_HOUR_LAST_OFFSET, last_hour);
                e.mem.set_u32(actor + ACTOR_PROCESS_OFFSET, p);
            }
            actor
        };

        let actors = vec![
            0u32,
            make_actor(e, 0, 1, None),
            make_actor(e, FORM_FLAG_200000, 1, Some((3, 5.0))),
            make_actor(e, FORM_FLAG_800, 1, Some((3, 5.0))),
            make_actor(e, FORM_FLAG_20, 1, Some((3, 5.0))),
            make_actor(e, 0, 1, Some((2, 5.0))),
            make_actor(e, 0, 0, Some((3, 9.5))),
            make_actor(e, 0, 1, Some((3, -1.0))),
            make_actor(e, 0, 1, Some((3, 9.5))),
            make_actor(e, 0, 1, Some((3, 8.5))),
            make_actor(e, 0, 1, Some((3, 12.0))),
            make_actor(e, 0, 1, Some((3, 9.9))),
        ];
        let items = e.mem.alloc(u32::try_from(actors.len() * 4).unwrap());
        for (i, &actor) in actors.iter().enumerate() {
            e.mem.set_u32(items + u32::try_from(i).unwrap() * 4, actor);
        }
        let lists = e.mem.alloc(0x50);
        let array_at = lists + 4;
        e.mem.set_u32(array_at + ARRAY_ITEMS_OFFSET, items);
        e.mem.set_u32(array_at + 0x10 + 3 * 4, 0);
        e.mem.set_u32(
            array_at + 0x20 + 3 * 4,
            u32::try_from(actors.len()).unwrap(),
        );
        (Ptr::new(lists), actors)
    }

    /// `update_low`'s direct fast loop matches the fallback across every actor branch,
    /// `UPDATES_DISABLED`, time-budget cutoff, exact actor indices, and stepped-thread fallback.
    #[test]
    fn update_low_fast_matches_fallback_and_slice_steps() {
        let map_events = |events: &[(u32, u32)], actors: &[u32]| -> Vec<(u32, usize)> {
            events
                .iter()
                .map(|&(tag, actor)| (tag, actors.iter().position(|&a| a == actor).unwrap()))
                .collect()
        };
        for (updates_disabled, budget_ms, time, all) in [
            (0u8, 10_000u32, 0.0f32, 1u32),
            (0, 1_000, 0.0, 0),
            (0, 10_000, 0.25, 1),
            (1, 10_000, 0.0, 1),
        ] {
            let mut fast = Engine::new();
            let mut slow = fallback_engine();
            let (fl, f_actors) = setup_fixture(&mut fast, updates_disabled, budget_ms);
            let (sl, s_actors) = setup_fixture(&mut slow, updates_disabled, budget_ms);
            assert!(
                !fast.typed_noting_direct()
                    && fast.slice_hook.is_none()
                    && fast.typed_direct(dispatch::FAMILY, 0x0096_8670)
                    && fast.typed_direct(leaf::FAMILY, 0x0087_7a30)
                    && fast.typed_direct(leaf::FAMILY, 0x008d_8520)
                    && fast.typed_direct(leaf::FAMILY, 0x0057_6d30)
                    && fast.typed_direct(leaf::FAMILY, 0x0044_0da0)
                    && fast.typed_direct(leaf::FAMILY, 0x0044_0d80)
                    && fast.typed_direct(leaf::FAMILY, 0x0045_cd60)
                    && fast.typed_direct(leaf::FAMILY, 0x0043_7bb0)
                    && fast.typed_direct(FAMILY, 0x007d_f1f0)
            );
            assert!(!slow.typed_direct(dispatch::FAMILY, 0x0096_8670));

            TICKS.with(|t| t.set(0));
            EVENTS.with(|ev| ev.borrow_mut().clear());
            update_low(&mut fast, fl, time, all);
            let f_events = map_events(&EVENTS.with(|ev| ev.borrow().clone()), &f_actors);
            let f_saved = fast.mem.u32(SAVED_INDEX);

            TICKS.with(|t| t.set(0));
            EVENTS.with(|ev| ev.borrow_mut().clear());
            update_low(&mut slow, sl, time, all);
            let s_events = map_events(&EVENTS.with(|ev| ev.borrow().clone()), &s_actors);
            let s_saved = slow.mem.u32(SAVED_INDEX);

            assert_eq!(
                f_saved, s_saved,
                "saved index disabled={updates_disabled} budget={budget_ms}"
            );
            assert_eq!(
                f_events, s_events,
                "events (tag, actor_idx) disabled={updates_disabled} budget={budget_ms}"
            );

            let mut fast_step = Engine::new();
            let mut slow_step = fallback_engine();
            let (fls, _) = setup_fixture(&mut fast_step, updates_disabled, budget_ms);
            let (sls, _) = setup_fixture(&mut slow_step, updates_disabled, budget_ms);
            TICKS.with(|t| t.set(0));
            let (_, f_steps) =
                record_slice_steps(&mut fast_step, |e| update_low(e, fls, time, all));
            TICKS.with(|t| t.set(0));
            let (_, s_steps) =
                record_slice_steps(&mut slow_step, |e| update_low(e, sls, time, all));
            assert_eq!(
                f_steps, s_steps,
                "slice steps disabled={updates_disabled} budget={budget_ms}"
            );
        }
    }
}
