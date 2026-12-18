use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::columns;
use crate::graph::columns::CachedDeltas;
use crate::graph::columns::ColumnKey;
use crate::graph::columns::ColumnReader;
use crate::graph::columns::Delta;
use crate::graph::columns::DeltaRef;
use crate::graph::columns::Deltas;
use crate::graph::columns::Mark;
use crate::graph::columns::PART_BYTES;
use crate::graph::upgrade;
use crate::graph::upgrade::UpgradeBudget;
use crate::storage::Peek;
use crate::storage::ReadTransaction;
use crate::storage::Table;

use super::Folding;
use super::fold::holds_alone;

impl<T: ReadTransaction> GraphTx<T> {
    /// The row groups, from the delta key `cursor` on, whose deltas `folding` picks, as many as
    /// `budget` allows by the bytes of their deltas, and the key to go on from when it stopped
    /// early. A group whose deltas hold a value too large to share a part is found by the length
    /// or the bytes the store holds at hand for each delta, never by reading a value stored apart.
    pub(crate) fn delta_groups(
        &self,
        cursor: Option<&[u8]>,
        budget: &mut UpgradeBudget,
        folding: Folding,
    ) -> Result<(Vec<u64>, Option<Vec<u8>>), GraphError> {
        let (start, end) = columns::all_deltas_range();
        let mut groups: Vec<u64> = Vec::new();
        let mut next = None;
        let complete = upgrade::finished(self.transaction.visit_range_peek(
            Table::NodeColumns,
            cursor.unwrap_or(&start),
            &end,
            |key, peek| {
                let (group, erase) = match columns::parse_key(key)? {
                    ColumnKey::Delta { group, .. } => (group, false),
                    ColumnKey::Erase { group } => (group, true),
                    _ => {
                        return Err(GraphError::Corrupt(
                            "a property column segment lies among deltas",
                        )
                        .into());
                    }
                };
                let length = match peek {
                    Peek::Apart(length) => length,
                    Peek::Bytes(bytes) => bytes.len(),
                };
                if groups.last() == Some(&group) {
                    budget.spend(length);
                    return Ok(());
                }
                let picked = match peek {
                    _ if folding == Folding::Every => true,
                    _ if erase => false,
                    Peek::Apart(length) if length <= PART_BYTES => false,
                    Peek::Apart(_) => match self.transaction.get(Table::NodeColumns, key) {
                        Ok(Some(bytes)) => holds_alone(DeltaRef::parse(key, &bytes)?)?,
                        Ok(None) => {
                            return Err(
                                GraphError::Corrupt("a delta vanished as it was read").into()
                            );
                        }
                        Err(error) => return Err(GraphError::from(error).into()),
                    },
                    Peek::Bytes(bytes) => holds_alone(DeltaRef::parse(key, bytes)?)?,
                };
                if picked {
                    if budget.full() {
                        next = Some(columns::delta_key(group, 0).to_vec());
                        return Err(upgrade::Scan::Full);
                    }
                    budget.spend(length);
                    groups.push(group);
                }
                Ok(())
            },
        ))?;
        Ok((groups, if complete { None } else { next }))
    }

    fn load_deltas(&self, group: u64) -> Result<(Deltas, u16), GraphError> {
        let mut deltas = Deltas::new();
        let mut dead = 0;
        self.transaction.visit_prefix(
            Table::NodeColumns,
            &columns::deltas_prefix(group),
            |key, value| {
                match columns::parse_key(key)? {
                    ColumnKey::Delta { slot, .. } => deltas.push((slot, Delta::load(key, value)?)),
                    ColumnKey::Erase { .. } => dead = columns::parse_erase_mark(key, value)?,
                    _ => {
                        return Err(GraphError::Corrupt(
                            "a property column segment lies among deltas",
                        ));
                    }
                }
                Ok::<(), GraphError>(())
            },
        )?;
        Ok((deltas, dead))
    }

    pub(super) fn load_slot_deltas(
        &self,
        group: u64,
        from: usize,
        to: usize,
    ) -> Result<Deltas, GraphError> {
        let mut deltas = Deltas::new();
        self.transaction.visit_range(
            Table::NodeColumns,
            &columns::delta_key(group, from),
            &columns::delta_key(group, to),
            |key, value| {
                let ColumnKey::Delta { slot, .. } = columns::parse_key(key)? else {
                    return Err(GraphError::Corrupt(
                        "a property column segment lies among deltas",
                    ));
                };
                deltas.push((slot, Delta::load(key, value)?));
                Ok::<(), GraphError>(())
            },
        )?;
        Ok(deltas)
    }

    fn probe_delta(&self, group: u64, slot: usize) -> Result<Option<Delta>, GraphError> {
        let key = columns::delta_key(group, slot);
        self.transaction
            .get_with(Table::NodeColumns, &key, |bytes| Delta::load(&key, bytes))
    }

    pub(crate) fn committed_groups(&self) -> Option<(u64, &crate::graph::SharedGroupStates)> {
        if !T::SEES_ONLY_COMMITTED {
            return None;
        }
        Some((self.transaction.position()?, self.committed.as_deref()?))
    }

    fn learned_deltas(&self, group: u64) -> Result<CachedDeltas, GraphError> {
        let (deltas, dead) = self.load_deltas(group)?;
        if let Some((at, states)) = self.committed_groups()
            && let Ok(mut states) = states.try_lock()
        {
            states.learn(group, at, deltas.len(), dead);
        }
        Ok(CachedDeltas::Loaded {
            deltas,
            mark: Mark::of(dead),
        })
    }

    pub(super) fn stored_delta<'r>(
        &self,
        reader: &'r mut ColumnReader,
        group: u64,
        slot: usize,
    ) -> Result<Option<&'r Delta>, GraphError> {
        Ok(self.marked_delta(reader, group, slot)?.0)
    }

    pub(super) fn marked_delta<'r>(
        &self,
        reader: &'r mut ColumnReader,
        group: u64,
        slot: usize,
    ) -> Result<(Option<&'r Delta>, bool), GraphError> {
        let read = match reader.deltas.get(&group) {
            Some(CachedDeltas::Probed { slot: probed, .. }) if usize::from(*probed) != slot => {
                Some(self.learned_deltas(group)?)
            }
            Some(_) => None,
            None => match self.committed_groups() {
                Some((at, states)) => {
                    let known = states
                        .try_lock()
                        .ok()
                        .and_then(|states| states.at(group, at));
                    match known {
                        Some((0, dead)) => Some(CachedDeltas::Loaded {
                            deltas: Deltas::new(),
                            mark: Mark::of(dead),
                        }),
                        Some((_, dead)) => Some(self.probed(group, slot, Mark::of(dead))?),
                        None => Some(self.learned_deltas(group)?),
                    }
                }
                None => Some(self.probed(group, slot, Mark::Unknown)?),
            },
        };
        let cached = match read {
            Some(read) => Some(reader.deltas.insert(group, read)),
            None => reader.deltas.get(&group),
        };
        Ok(match cached {
            Some(CachedDeltas::Probed { delta, mark, .. }) => {
                (delta.as_ref(), *mark != Mark::Unmarked)
            }
            Some(CachedDeltas::Loaded { deltas, mark }) => {
                (columns::find_delta(deltas, slot), *mark != Mark::Unmarked)
            }
            None => (None, true),
        })
    }

    fn probed(&self, group: u64, slot: usize, mark: Mark) -> Result<CachedDeltas, GraphError> {
        Ok(CachedDeltas::Probed {
            slot: u16::try_from(slot).map_err(|_| GraphError::Corrupt("a slot past its group"))?,
            mark,
            delta: self.probe_delta(group, slot)?,
        })
    }

    #[cold]
    pub(super) fn erase_marked(
        &self,
        reader: &mut ColumnReader,
        group: u64,
    ) -> Result<bool, GraphError> {
        let held = match reader.deltas.get(&group) {
            Some(CachedDeltas::Probed { mark, .. } | CachedDeltas::Loaded { mark, .. }) => *mark,
            None => Mark::Unknown,
        };
        if held != Mark::Unknown {
            return Ok(held == Mark::Marked);
        }
        let dead = match self.columns.get(&group) {
            Some(edit) => edit.stored_dead(),
            None => {
                let key = columns::erase_key(group);
                match self.transaction.get(Table::NodeColumns, &key)? {
                    Some(bytes) => columns::parse_erase_mark(&key, &bytes)?,
                    None => 0,
                }
            }
        };
        if let Some(CachedDeltas::Probed { mark, .. } | CachedDeltas::Loaded { mark, .. }) =
            reader.deltas.get(&group)
        {
            *mark = Mark::of(dead);
        }
        Ok(dead > 0)
    }
}
