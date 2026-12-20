use super::{
    arg, column_names, delivery_arg, input, invalid, lookup, row_matches, table_at, target_loc,
    text_eq, timeout_arg, unsupported, value_text, Ctx, Delivery, Locator, Outcome, Receipt, Res,
    TableModel, Tree, Win, DEFAULT_TIMEOUT_S,
};
use serde_json::{json, Value};
use tokio::time::{Duration, Instant};

fn start(value: &Value) -> Res<(usize, usize)> {
    let bad = || invalid("start must be an A1 address or zero-based [row, column]");
    if value.is_null() {
        return Ok((0, 0));
    }
    if let Some(pair) = value.as_array() {
        let index = |v: &Value| {
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(bad)
        };
        if let [row, col] = pair.as_slice() {
            return Ok((index(row)?, index(col)?));
        }
        return Err(bad());
    }
    let address = value.as_str().ok_or_else(bad)?;
    let (letters, digits) =
        address.split_at(address.bytes().take_while(u8::is_ascii_alphabetic).count());
    if letters.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return Err(bad());
    }
    let col = letters
        .bytes()
        .try_fold(0usize, |n, c| {
            n.checked_mul(26)?
                .checked_add(usize::from(c.to_ascii_uppercase() - b'A' + 1))
        })
        .ok_or_else(bad)?;
    let row = digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .ok_or_else(bad)?;
    Ok((row, col - 1))
}

fn scalar(v: &Value) -> Res<String> {
    if v.is_array() || v.is_object() {
        return Err(invalid("a grid cell must be scalar or None"));
    }
    Ok(value_text(v))
}

fn records_to_rows(records: &[Value], names: &[String]) -> Res<Vec<Vec<(usize, String)>>> {
    let mut rows = Vec::with_capacity(records.len());
    for record in records {
        let fields = record
            .as_object()
            .ok_or_else(|| invalid("append needs a list of records"))?;
        let mut row = Vec::with_capacity(fields.len());
        for (column, value) in fields {
            let mut hits = names
                .iter()
                .enumerate()
                .filter(|(_, name)| text_eq(name, column));
            let (idx, _) = hits
                .next()
                .ok_or_else(|| lookup(format!("unknown column {column:?}")))?;
            if hits.next().is_some() || row.iter().any(|(key, _)| *key == idx) {
                return Err(lookup(format!("ambiguous column {column:?}")));
            }
            row.push((idx, scalar(value)?));
        }
        if !row.iter().any(|(_, s)| !s.trim().is_empty()) {
            return Err(invalid("cannot append an empty row"));
        }
        row.sort_by_key(|(index, _)| *index);
        rows.push(row);
    }
    Ok(rows)
}

struct Grid {
    win: Win,
    tree: Tree,
    model: TableModel,
    names: Vec<String>,
}

impl Grid {
    async fn read(ctx: &Ctx<'_>, loc: &Locator, timeout: Duration) -> Res<Self> {
        let (win, tree, model) = table_at(ctx, loc, Instant::now() + timeout).await?;
        if !tree.complete || tree.truncated || tree.degraded.is_some() {
            return Err(lookup(
                "the visible grid is incomplete; cannot establish destination cells",
            ));
        }
        let names = column_names(&model);
        Ok(Self {
            win,
            tree,
            model,
            names,
        })
    }

    fn next_blank(&self) -> Option<usize> {
        let index = self
            .model
            .rows
            .iter()
            .rposition(|row| row.texts.iter().any(|s| !s.trim().is_empty()))
            .map_or(0, |i| i + 1);
        (index < self.model.rows.len()).then_some(index)
    }

    fn cell(&self, row: usize, col: usize) -> Res<(&str, &str)> {
        let record = self
            .model
            .rows
            .get(row)
            .ok_or_else(|| lookup(format!("no destination row at index {row}")))?;
        let node = record
            .cells
            .get(col)
            .copied()
            .flatten()
            .and_then(|i| self.tree.nodes.get(i))
            .ok_or_else(|| lookup(format!("missing cell at [{row}, {col}]")))?;
        let token = node
            .token
            .as_deref()
            .filter(|_| node.enabled != Some(false))
            .ok_or_else(|| {
                unsupported(format!(
                    "cell [{row}, {col}] is not writable through accessibility"
                ))
            })?;
        Ok((token, node.value.as_deref().unwrap_or(&record.texts[col])))
    }

    fn same_destination(&self, next: &Self) -> bool {
        self.win.pid == next.win.pid
            && self.win.id == next.win.id
            && self.names == next.names
            && self.tree.nodes[self.model.table].automation_id
                == next.tree.nodes[next.model.table].automation_id
    }

    async fn write(
        mut self,
        ctx: &Ctx<'_>,
        loc: &Locator,
        rc: &mut Receipt,
        first: usize,
        rows: &[Vec<(usize, String)>],
        delivery: Delivery,
    ) -> Res<Outcome> {
        rc.multi = true;
        let mut written = 0;
        let mut unchanged = 0;
        let progress = |done, written, unchanged| json!({"processed":done,"remaining":rows.len()-done,"written":written,"unchanged":unchanged});
        rc.value = progress(0, written, unchanged);
        for (i, columns) in rows.iter().enumerate() {
            let row = first
                .checked_add(i)
                .ok_or_else(|| invalid("row index overflow"))?;
            for (col, _) in columns {
                self.cell(row, *col)?;
            }
        }
        for (i, columns) in rows.iter().enumerate() {
            let row = first + i;
            for (col, want) in columns {
                let (token, current) = self.cell(row, *col)?;
                if current == want {
                    unchanged += 1;
                    continue;
                }
                let args = json!({"pid":self.win.pid,"window_id":self.win.id,"element_token":token,"value":want});
                input(ctx, rc, "set_value", args, Some(delivery)).await?;
                let next = Self::read(ctx, loc, Duration::ZERO).await?;
                if !self.same_destination(&next) || next.cell(row, *col)?.1 != want {
                    return Err(lookup(format!(
                        "grid changed or cell [{row}, {col}] did not read back"
                    )));
                }
                for (j, old) in self
                    .model
                    .rows
                    .iter()
                    .enumerate()
                    .take(first + rows.len())
                    .skip(first)
                {
                    let fresh = next
                        .model
                        .rows
                        .get(j)
                        .ok_or_else(|| lookup("the destination row disappeared"))?;
                    if old.texts.len() != fresh.texts.len()
                        || old
                            .texts
                            .iter()
                            .zip(&fresh.texts)
                            .enumerate()
                            .any(|(k, (before, after))| (j != row || k != *col) && before != after)
                    {
                        return Err(lookup(format!(
                            "grid changed while writing row {row}; inspect remaining cells"
                        )));
                    }
                }
                self = next;
                written += 1;
                rc.value = progress(i, written, unchanged);
            }
            rc.value = progress(i + 1, written, unchanged);
        }
        Ok(Outcome::new(
            if written == 0 {
                "unchanged"
            } else {
                "confirmed"
            },
            Value::Null,
            rc.value.clone(),
        ))
    }
}

pub(super) async fn write_matrix(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let (row, col) = start(&args["start"])?;
    let cells = arg(args, "rows")?
        .as_array()
        .ok_or_else(|| invalid("write_matrix needs rows"))?;
    let mut rows = Vec::with_capacity(cells.len());
    let mut width = None;
    for line in cells {
        let values = line
            .as_array()
            .ok_or_else(|| invalid("each row must be a list"))?;
        if values.is_empty() || width.is_some_and(|n| n != values.len()) {
            return Err(invalid("write_matrix needs a rectangular range"));
        }
        width = Some(values.len());
        let mut columns = Vec::new();
        for (offset, val) in values.iter().enumerate() {
            columns.push((
                col.checked_add(offset)
                    .ok_or_else(|| invalid("column index overflow"))?,
                scalar(val)?,
            ));
        }
        rows.push(columns);
    }
    let grid = Grid::read(ctx, &loc, timeout_arg(args, DEFAULT_TIMEOUT_S)?).await?;
    grid.write(ctx, &loc, rc, row, &rows, delivery_arg(args)?)
        .await
}

pub(super) async fn append(ctx: &Ctx<'_>, args: &Value, rc: &mut Receipt) -> Res<Outcome> {
    let loc = target_loc(args)?;
    let records = arg(args, "records")?
        .as_array()
        .ok_or_else(|| invalid("append needs a list of records"))?;
    let grid = Grid::read(ctx, &loc, timeout_arg(args, DEFAULT_TIMEOUT_S)?).await?;
    let rows = records_to_rows(records, &grid.names)?;
    let first = if rows.is_empty() {
        0
    } else {
        grid.next_blank()
            .ok_or_else(|| unsupported("this grid has no blank row after its data"))?
    };
    grid.write(ctx, &loc, rc, first, &rows, delivery_arg(args)?)
        .await
}

pub(super) async fn insert_keyed(
    ctx: &Ctx<'_>,
    loc: &Locator,
    record: &Value,
    keys: &[String],
    rc: &mut Receipt,
    delivery: Delivery,
) -> Res<bool> {
    let grid = Grid::read(ctx, loc, Duration::ZERO).await?;
    let Some(first) = grid.next_blank() else {
        return Ok(false);
    };
    let pairs = keys
        .iter()
        .map(|k| Ok((k.clone(), scalar(&record[k])?)))
        .collect::<Res<Vec<_>>>()?;
    for row in &grid.model.rows {
        if row_matches(&grid.names, row, &pairs)? {
            return Err(lookup("upsert key appeared while inserting"));
        }
    }
    let rows = records_to_rows(std::slice::from_ref(record), &grid.names)?;
    grid.write(ctx, loc, rc, first, &rows, delivery).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{run, Driver, Receipts};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Sheet {
        data: Mutex<[[String; 2]; 3]>,
        writes: Mutex<Vec<usize>>,
        ignore: Option<usize>,
    }

    #[async_trait::async_trait]
    impl Driver for Sheet {
        async fn raw(&self, op: &str, args: Value) -> Res<Value> {
            let mut rows = self.data.lock().unwrap();
            let mut writes = self.writes.lock().unwrap();
            match op {
                "list_windows" => Ok(
                    json!({"windows":[{"window_id":9,"pid":5,"title":"Ledger","bounds":{"x":0,"y":0,"width":640,"height":480}}]}),
                ),
                "get_window_state" => {
                    let mut elements = vec![
                        json!({"role":"table","element_index":1,"label":"Orders"}),
                        json!({"role":"column header","element_index":2,"parent_index":1,"label":"ID"}),
                        json!({"role":"column header","element_index":3,"parent_index":1,"label":"Amount"}),
                    ];
                    for (i, row) in rows.iter().enumerate() {
                        elements.push(json!({"role":"row","element_index":10+i,"parent_index":1}));
                        for (j, val) in row.iter().enumerate() {
                            let index = i * 2 + j;
                            elements.push(json!({"role":"table cell","element_index":20+index,"parent_index":10+i,"value":val,
                            "element_token":format!("{}:{index}",writes.len())}));
                        }
                    }
                    Ok(json!({"elements":elements,"elements_complete":true}))
                }
                "set_value" => {
                    let (revision, cell) = args["element_token"]
                        .as_str()
                        .unwrap()
                        .split_once(':')
                        .unwrap();
                    assert_eq!(revision, writes.len().to_string(), "reused a stale token");
                    assert_eq!(args["window_id"], 9);
                    let cell = cell.parse::<usize>().unwrap();
                    writes.push(cell);
                    if self.ignore != Some(cell) {
                        rows[cell / 2][cell % 2] = args["value"].as_str().unwrap().into();
                    }
                    Ok(json!({"effect":"unverifiable","route":"accessibility"}))
                }
                _ => panic!("unexpected grid operation {op}"),
            }
        }
    }

    impl Sheet {
        async fn perform(&self, receipts: &Receipts, op: &str, mut args: Value) -> Res<Value> {
            args["target"] = json!({"scope":{"kind":"pinned","id":9,"pid":5},"path":[{"kind":"find","role":"table","name":"Orders"}]});
            args["timeout"] = json!(0);
            run(self, receipts, "grid-test", op, args).await
        }
    }

    #[test]
    fn addresses_and_column_mapping_are_unambiguous() {
        assert_eq!(start(&json!("aa2")).unwrap(), (1, 26));
        assert_eq!(start(&json!([1, 26])).unwrap(), (1, 26));
        for value in [
            json!("A0"),
            json!("1"),
            json!("A"),
            json!("Aé"),
            json!([-1, 0]),
            json!("Z".repeat(90) + "2"),
        ] {
            assert!(start(&value).is_err());
        }
        let names = vec!["ID".into(), "ID".into()];
        assert!(records_to_rows(&[json!({"ID":1})], &names).is_err());
        assert!(records_to_rows(&[json!({"unknown":1})], &names).is_err());
    }

    #[tokio::test]
    async fn appends_by_column_and_upsert_converges_without_replaying_input() {
        let s = Sheet::default();
        let r = Receipts::default();
        let record = json!({"Amount":15,"ID":"a"});
        let result = s
            .perform(&r, "append", json!({"records":[record]}))
            .await
            .unwrap();
        assert_eq!(result["effect"], "confirmed");
        assert_eq!(result["value"]["written"], 2);
        let both = json!({"key":"ID","records":[record,{"ID":"b","Amount":9}]});
        let inserted = s.perform(&r, "upsert", both.clone()).await.unwrap();
        assert_eq!(inserted["inserted"], json!([["b"]]));
        let again = s.perform(&r, "upsert", both).await.unwrap();
        assert_eq!(again["unchanged"], json!([["a"], ["b"]]));
        assert_eq!(s.data.lock().unwrap()[1], ["b", "9"]);
        assert_eq!(*s.writes.lock().unwrap(), [0, 1, 2, 3]);
    }

    #[tokio::test]
    async fn rejects_invalid_ranges_before_writing_and_preserves_the_confirmed_prefix() {
        let s = Sheet {
            ignore: Some(3),
            ..Default::default()
        };
        let r = Receipts::default();
        for range in [
            json!({"rows":[[1],[2,3]]}),
            json!({"rows":[[1,2]],"start":"B1"}),
        ] {
            assert!(s.perform(&r, "write_matrix", range).await.is_err());
        }
        assert!(s.writes.lock().unwrap().is_empty());
        let error = s
            .perform(
                &r,
                "write_matrix",
                json!({"rows":[[12],[13],[14]],"start":"B1"}),
            )
            .await
            .unwrap_err();
        assert!(error.contains("read back"), "{error}");
        assert_eq!(*s.writes.lock().unwrap(), [1, 3]);
        let receipt = r.last("grid-test").unwrap();
        assert_eq!(receipt["effect"], "partial");
        assert_eq!(receipt["value"]["processed"], 1);
        assert_eq!(receipt["value"]["remaining"], 2);
    }
}
