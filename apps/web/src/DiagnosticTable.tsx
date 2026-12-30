import type { ReactNode } from 'react';

export type Column<T> = [string, (row: T) => ReactNode];

interface Props<T> {
  title: string;
  heading: string;
  rows: T[];
  label: (row: T) => ReactNode;
  columns: Column<T>[];
}

/** Row headers stay visible as the table wraps into labelled cards.
 * Retain the column headers for assistive technology at every width. */
export function DiagnosticTable<T extends { key: string }>({ title, heading, rows, label, columns }: Props<T>) {
  return (
    <div className="diagnostic-table table-scroll" tabIndex={0} role="region" aria-label={title}>
      <table>
        <thead>
          <tr>
            <th scope="col">{heading}</th>
            {columns.map(([name]) => <th key={name} scope="col" className="num">{name}</th>)}
          </tr>
        </thead>
        <tbody>
          {rows.map(row => (
            <tr key={row.key}>
              <th scope="row">{label(row)}</th>
              {columns.map(([name, value]) => (
                <td className="num" key={name}>
                  <span className="diagnostic-field" aria-hidden="true">{name}</span>
                  <span>{value(row)}</span>
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
