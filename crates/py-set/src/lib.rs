//! A CPython 3.13 `set` of ints that iterates in CPython's order.
//!
//! CPython keeps a set in an open-addressing hash table (Objects/setobject.c) and iterates it
//! slot by slot, so `{8, 1}` gives 8 first and the order changes as the table grows. Where the
//! original iterates a set of ints and the order reaches output (the order of writes, of results
//! or of ids handed out), a `BTreeSet` or insertion order differs. [`IntSet`] keeps the same
//! table: the int hash (`hash(n)`, modulus 2**61 - 1, -1 becomes -2), linear probing over 9 more
//! slots, perturbation by 5 bits, dummies left by removals (an added value takes the last dummy
//! its probe chain passed), and growth to four times the used count once 3/5 of the table is
//! filled. Proved slot for slot against CPython 3.13.9 (`tests/cpython.rs`).
#![forbid(unsafe_code)]

const MIN_SIZE: usize = 8;
const LINEAR_PROBES: usize = 9;
const PERTURB_SHIFT: u32 = 5;
const MODULUS: u64 = (1 << 61) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Empty,
    Dummy,
    Used(i64),
}

/// `hash(n)` of a Python int.
pub fn hash(value: i64) -> i64 {
    // INFALLIBLE: the remainder is below 2**61, so it fits an i64.
    let magnitude = i64::try_from(value.unsigned_abs() % MODULUS).unwrap_or(i64::MAX);
    match if value < 0 { -magnitude } else { magnitude } {
        -1 => -2,
        h => h,
    }
}

/// The table index a hash starts probing at, and its perturbation (both `(size_t)hash`).
fn start(value: i64, mask: usize) -> (usize, u64) {
    let perturb = hash(value).cast_unsigned();
    // The mask keeps the index below the table length; the cast only drops high bits.
    (perturb as usize & mask, perturb)
}

fn next(i: usize, perturb: &mut u64, mask: usize) -> usize {
    *perturb >>= PERTURB_SHIFT;
    i.wrapping_mul(5)
        .wrapping_add(1)
        .wrapping_add(*perturb as usize)
        & mask
}

/// A Python `set` whose items are ints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntSet {
    table: Vec<Slot>,
    fill: usize,
    used: usize,
}

impl Default for IntSet {
    fn default() -> Self {
        Self::new()
    }
}

impl IntSet {
    /// `set()`.
    pub fn new() -> Self {
        IntSet {
            table: vec![Slot::Empty; MIN_SIZE],
            fill: 0,
            used: 0,
        }
    }

    /// `len(s)`.
    pub fn len(&self) -> usize {
        self.used
    }

    /// `not s`.
    pub fn is_empty(&self) -> bool {
        self.used == 0
    }

    /// `value in s`.
    pub fn contains(&self, value: i64) -> bool {
        matches!(self.table[self.lookup(value)], Slot::Used(_))
    }

    /// `s.add(value)` (`set_add_entry`); true when the value was not in the set.
    pub fn insert(&mut self, value: i64) -> bool {
        let mask = self.table.len() - 1;
        let (mut i, mut perturb) = start(value, mask);
        let mut free = None;
        loop {
            let probes = if i + LINEAR_PROBES <= mask {
                LINEAR_PROBES
            } else {
                0
            };
            for j in i..=i + probes {
                match self.table[j] {
                    Slot::Empty => {
                        self.used += 1;
                        if let Some(slot) = free {
                            self.table[slot] = Slot::Used(value);
                            return true;
                        }
                        self.fill += 1;
                        self.table[j] = Slot::Used(value);
                        if self.fill * 5 >= mask * 3 {
                            let used = self.used;
                            self.resize(if used > 50_000 { used * 2 } else { used * 4 });
                        }
                        return true;
                    }
                    Slot::Used(item) if item == value => return false,
                    // CPython 3.13 keeps the last dummy of the chain, not the first.
                    Slot::Dummy => free = Some(j),
                    _ => {}
                }
            }
            i = next(i, &mut perturb, mask);
        }
    }

    /// `s.discard(value)`; true when the value was in the set.
    pub fn remove(&mut self, value: i64) -> bool {
        let slot = self.lookup(value);
        if !matches!(self.table[slot], Slot::Used(_)) {
            return false;
        }
        self.table[slot] = Slot::Dummy;
        self.used -= 1;
        true
    }

    /// The items in CPython's iteration order.
    pub fn iter(&self) -> impl Iterator<Item = i64> + '_ {
        self.table.iter().filter_map(|slot| match slot {
            Slot::Used(value) => Some(*value),
            _ => None,
        })
    }

    /// `set_lookkey`: the slot holding the value, or the empty slot that ends its probe chain.
    fn lookup(&self, value: i64) -> usize {
        probe(&self.table, value, |slot| {
            matches!(slot, Slot::Empty) || slot == Slot::Used(value)
        })
    }

    /// `set_table_resize(so, minused)`: a table over twice `minused`, refilled in slot order.
    fn resize(&mut self, minused: usize) {
        let mut size = MIN_SIZE;
        while size <= minused {
            size <<= 1;
        }
        let old = std::mem::replace(&mut self.table, vec![Slot::Empty; size]);
        self.fill = self.used;
        for slot in old {
            if let Slot::Used(value) = slot {
                // set_insert_clean: the first empty slot of the probe chain.
                let j = probe(&self.table, value, |slot| slot == Slot::Empty);
                self.table[j] = slot;
            }
        }
    }
}

/// The first slot of the value's probe chain that `stop` accepts (the table always has one empty).
fn probe(table: &[Slot], value: i64, stop: impl Fn(Slot) -> bool) -> usize {
    let mask = table.len() - 1;
    let (mut i, mut perturb) = start(value, mask);
    loop {
        let probes = if i + LINEAR_PROBES <= mask {
            LINEAR_PROBES
        } else {
            0
        };
        if let Some(j) = (i..=i + probes).find(|&j| stop(table[j])) {
            return j;
        }
        i = next(i, &mut perturb, mask);
    }
}

impl FromIterator<i64> for IntSet {
    /// `{a, b, ...}` or `set(list)`: the items added one by one.
    fn from_iter<T: IntoIterator<Item = i64>>(items: T) -> Self {
        let mut set = IntSet::new();
        for item in items {
            set.insert(item);
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_ints_follow_their_slots() {
        let set: IntSet = [8, 1].into_iter().collect();
        assert_eq!(set.iter().collect::<Vec<_>>(), [8, 1]);
        assert_eq!(hash(-1), -2);
        assert_eq!(hash((1 << 61) - 1), 0);
        assert_eq!(hash(-(1 << 61)), -2);
    }
}
