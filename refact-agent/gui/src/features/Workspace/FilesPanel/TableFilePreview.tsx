import Papa from "papaparse";
import type { Row, Sheet } from "read-excel-file/browser";
import { useEffect, useMemo, useState } from "react";

import {
  Button,
  EmptyState,
  ErrorState,
  LoadingState,
} from "../../../components/ui";
import styles from "./FilesPanel.module.css";

const ROWS_PER_PAGE = 100;

type DelimitedFormat = "CSV" | "TSV";
type EditCell = (row: number, column: number, value: string) => void;

const cellText = (cell: Row<string>[number] | undefined) =>
  cell instanceof Date ? cell.toISOString() : cell?.toString() ?? "";

function columnName(index: number) {
  let label = "";
  for (let n = index + 1; n > 0; n = Math.floor((n - 1) / 26)) {
    label = String.fromCharCode(65 + ((n - 1) % 26)) + label;
  }
  return label;
}

function TablePreview({
  rows,
  label,
  onEditCell,
}: {
  rows: Row<string>[];
  label: string;
  onEditCell?: EditCell;
}) {
  const [page, setPage] = useState(0);
  const [filter, setFilter] = useState("");
  const [filterColumn, setFilterColumn] = useState(-1);
  const [headers, setHeaders] = useState(false);
  const [sort, setSort] = useState<{ column: number; direction: number }>();
  const [activeCell, setActiveCell] = useState<{
    row: number;
    column: number;
    value: string;
  }>();
  const allowsEdit = onEditCell !== undefined;
  useEffect(() => {
    if (!allowsEdit) setActiveCell(undefined);
  }, [allowsEdit]);
  const columns = useMemo(
    () =>
      Array.from(
        { length: rows.reduce((count, row) => Math.max(count, row.length), 0) },
        (_, column) => column,
      ),
    [rows],
  );
  const visible = useMemo(() => {
    const search = filter.toLocaleLowerCase();
    const matches = (cell: Row<string>[number] | undefined) =>
      cellText(cell).toLocaleLowerCase().includes(search);
    const entries = rows
      .map((cells, row) => ({ cells, row }))
      .filter(({ cells, row }) => {
        if (headers && row === 0) return false;
        return (
          !search ||
          (filterColumn < 0
            ? cells.some(matches)
            : matches(cells[filterColumn]))
        );
      });
    if (sort) {
      const collator = new Intl.Collator(undefined, {
        numeric: true,
        sensitivity: "base",
      });
      entries.sort(
        (left, right) =>
          sort.direction *
          collator.compare(
            cellText(left.cells[sort.column]),
            cellText(right.cells[sort.column]),
          ),
      );
    }
    return entries;
  }, [filter, filterColumn, headers, rows, sort]);
  if (!rows.length || !columns.length) {
    return <EmptyState title="No table data" variant="full" />;
  }
  const lastPage = Math.max(0, Math.ceil(visible.length / ROWS_PER_PAGE) - 1);
  const currentPage = Math.min(page, lastPage);
  const start = currentPage * ROWS_PER_PAGE;
  const end = Math.min(start + ROWS_PER_PAGE, visible.length);
  const header = headers ? rows.at(0) : undefined;
  const navigate = setPage;

  return (
    <>
      <div className={styles.tableToolbar}>
        <label>
          Filter rows
          <input
            type="search"
            value={filter}
            onChange={(event) => {
              setFilter(event.currentTarget.value);
              navigate(0);
            }}
          />
        </label>
        <label>
          Filter column
          <select
            value={filterColumn}
            onChange={(event) => {
              setFilterColumn(Number(event.currentTarget.value));
              navigate(0);
            }}
          >
            <option value={-1}>Any column</option>
            {columns.map((column) => (
              <option key={column} value={column}>
                {columnName(column)}
                {header && cellText(header[column])
                  ? `: ${cellText(header[column])}`
                  : ""}
              </option>
            ))}
          </select>
        </label>
        <label>
          <input
            type="checkbox"
            checked={headers}
            onChange={(event) => {
              setHeaders(event.currentTarget.checked);
              navigate(0);
            }}
          />
          First row is a header
        </label>
      </div>
      <div
        className={styles.tableScroll}
        tabIndex={0}
        aria-label={label}
        role="region"
      >
        <table className={styles.fileTable} aria-label={label}>
          <thead>
            <tr>
              <th scope="col">Row</th>
              {columns.map((column) => (
                <th
                  key={column}
                  scope="col"
                  aria-sort={
                    sort?.column === column
                      ? sort.direction === 1
                        ? "ascending"
                        : "descending"
                      : undefined
                  }
                >
                  <Button
                    aria-label={`Sort column ${columnName(column)}`}
                    onClick={() => {
                      setSort((previous) => ({
                        column,
                        direction:
                          previous?.column === column ? -previous.direction : 1,
                      }));
                      navigate(0);
                    }}
                    size="sm"
                    variant="plain"
                  >
                    {header && cellText(header[column])
                      ? cellText(header[column])
                      : columnName(column)}
                    {sort?.column === column
                      ? sort.direction === 1
                        ? " ↑"
                        : " ↓"
                      : ""}
                  </Button>
                  {header && onEditCell ? (
                    <Button
                      aria-label={`Edit header ${columnName(column)}`}
                      onClick={() =>
                        setActiveCell({
                          row: 0,
                          column,
                          value: cellText(header[column]),
                        })
                      }
                      size="sm"
                      variant="plain"
                    >
                      Edit
                    </Button>
                  ) : null}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {visible.slice(start, end).map(({ cells, row }) => (
              <tr key={row}>
                <th scope="row">{row + 1}</th>
                {columns.map((column) => {
                  const value = cellText(cells[column]);
                  return (
                    <td key={column}>
                      {onEditCell ? (
                        <button
                          className={styles.tableCellButton}
                          type="button"
                          aria-label={`Edit cell ${columnName(column)}${
                            row + 1
                          }${value ? `: ${value}` : ""}`}
                          onClick={() => setActiveCell({ row, column, value })}
                        >
                          {value}
                        </button>
                      ) : (
                        value
                      )}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
        {visible.length === 0 ? <EmptyState title="No matching rows" /> : null}
      </div>
      {activeCell && onEditCell ? (
        <form
          className={styles.tableToolbar}
          onSubmit={(event) => {
            event.preventDefault();
            onEditCell(activeCell.row, activeCell.column, activeCell.value);
            setActiveCell(undefined);
          }}
        >
          <label>
            Cell {columnName(activeCell.column)}
            {activeCell.row + 1}
            <textarea
              value={activeCell.value}
              onChange={(event) => {
                const value = event.currentTarget.value;
                setActiveCell({ ...activeCell, value });
              }}
            />
          </label>
          <Button type="submit" size="sm">
            Apply cell change
          </Button>
          <Button
            onClick={() => setActiveCell(undefined)}
            type="button"
            size="sm"
            variant="plain"
          >
            Cancel cell change
          </Button>
        </form>
      ) : null}
      {lastPage > 0 ? (
        <div className={styles.tableToolbar}>
          <Button
            disabled={currentPage === 0}
            onClick={() => navigate(currentPage - 1)}
            size="sm"
            variant="plain"
          >
            Previous rows
          </Button>
          <span aria-live="polite">
            Rows {start + 1}–{end} of {visible.length}
          </span>
          <Button
            disabled={currentPage === lastPage}
            onClick={() => navigate(currentPage + 1)}
            size="sm"
            variant="plain"
          >
            Next rows
          </Button>
        </div>
      ) : null}
    </>
  );
}

export function DelimitedFilePreview({
  content,
  format,
  onChange,
}: {
  content: string;
  format: DelimitedFormat;
  onChange?: (content: string) => void;
}) {
  const delimiter = format === "CSV" ? "," : "\t";
  const { data, ends, errors, linebreak, bom } = useMemo(() => {
    const data: string[][] = [];
    const ends: number[] = [];
    const errors: Papa.ParseError[] = [];
    const bom = content.startsWith("\uFEFF") ? 1 : 0;
    let linebreak = "\n";
    Papa.parse<string[]>(content, {
      delimiter,
      step: ({ data: row, errors: rowErrors, meta }) => {
        const end = meta.cursor + bom;
        if (end !== ends.at(-1)) {
          data.push(row);
          ends.push(end);
        }
        errors.push(...rowErrors);
        linebreak = meta.linebreak;
      },
    });
    return { data, ends, errors, linebreak, bom };
  }, [content, delimiter]);
  if (errors.length > 0) {
    return (
      <ErrorState
        title={`Could not render ${format}`}
        description={errors[0].message}
        variant="full"
      />
    );
  }
  const editCell: EditCell | undefined =
    onChange &&
    ((row, column, value) => {
      const cells = data[row];
      if ((cells[column] ?? "") === value) return;
      const edited = [...cells];
      for (let index = cells.length; index < column; index += 1)
        edited.push("");
      edited[column] = value;
      const start = row === 0 ? bom : ends[row - 1];
      const end = ends[row];
      const rawRecord = content.slice(start, end);
      const suffix = rawRecord.endsWith(linebreak) ? linebreak : "";
      const updated = Papa.unparse([edited], {
        delimiter,
        newline: linebreak,
        quotes: (cell, index) => index === 0 && cell === "",
      });
      onChange(content.slice(0, start) + updated + suffix + content.slice(end));
    });
  return (
    <TablePreview rows={data} label={`${format} table`} onEditCell={editCell} />
  );
}

const WorkbookPreviewError = ({ description }: { description: string }) => (
  <ErrorState
    title="Could not render Excel workbook"
    description={description}
    variant="full"
  />
);

type WorkbookResult = { sheets: Sheet<string>[] } | { error: string };

export function WorkbookFilePreview({ data }: { data: string }) {
  const [loaded, setLoaded] = useState<{
    data: string;
    result: WorkbookResult;
  }>();
  const [selection, setSelection] = useState(0);
  useEffect(() => {
    let current = true;
    const load = async () => {
      const { default: readXlsx } = await import("read-excel-file/browser");
      const bytes = Uint8Array.from(atob(data), (character) =>
        character.charCodeAt(0),
      );
      return readXlsx(bytes, { trim: false, parseNumber: (number) => number });
    };
    void load().then(
      (sheets) => {
        if (current) {
          setSelection(0);
          setLoaded({ data, result: { sheets } });
        }
      },
      (error: unknown) => {
        if (current) {
          setLoaded({
            data,
            result: {
              error: error instanceof Error ? error.message : String(error),
            },
          });
        }
      },
    );
    return () => {
      current = false;
    };
  }, [data]);
  if (!loaded || loaded.data !== data) {
    return <LoadingState label="Reading Excel workbook" variant="full" />;
  }
  if ("error" in loaded.result) {
    return <WorkbookPreviewError description={loaded.result.error} />;
  }
  const { sheets } = loaded.result;
  const sheet = sheets.at(selection);
  if (!sheet) {
    return <EmptyState title="No worksheets" variant="full" />;
  }
  return (
    <>
      <label className={styles.tableToolbar}>
        Worksheet
        <select
          value={selection}
          onChange={(event) => setSelection(Number(event.currentTarget.value))}
        >
          {sheets.map(({ sheet: name }, index) => (
            <option key={name} value={index}>
              {name}
            </option>
          ))}
        </select>
      </label>
      <TablePreview
        key={sheet.sheet}
        rows={sheet.data}
        label={`${sheet.sheet} worksheet`}
      />
    </>
  );
}
