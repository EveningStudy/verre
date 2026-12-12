export type Chart = {
  title: string;
  description: string;
  type: "line" | "bar";
  axis: string;
  labels: string[];
  series: { name: string; values: (number | null)[] }[];
  min: number;
  max: number;
  format: Intl.NumberFormat;
};

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

function finite(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function numberFormat(spec: Record<string, unknown>) {
  const format = record(spec.valueFormat) ? spec.valueFormat : {};
  const digits = (value: unknown) => finite(value) && Number.isInteger(value) && value >= 0 && value <= 10 ? value : undefined;
  const minimum = digits(format.minimumFractionDigits) ?? 0;
  const maximum = Math.max(minimum, digits(format.maximumFractionDigits) ?? digits(spec.valueDecimals) ?? 2);
  return new Intl.NumberFormat(undefined, {
    style: format.style === "percent" ? "percent" : "decimal",
    minimumFractionDigits: minimum,
    maximumFractionDigits: maximum,
  });
}

function chart(data: unknown): Chart | null {
  if (!record(data) || !record(data.spec) || !Array.isArray(data.rows)) return null;
  const { spec, rows, columns } = data;
  const { type, x: axis, y: measures, yDomain } = spec;
  if ((type !== "line" && type !== "bar") || typeof axis !== "string" || spec.series || spec.stacked) return null;
  const names: unknown[] = Array.isArray(measures) ? measures : [measures];
  if (!names.length || names.length > 8 || !rows.length || rows.length > 500 || new Set(names).size !== names.length) return null;
  if (columns !== undefined && (!Array.isArray(columns) || columns.length > 128 || new Set(columns).size !== columns.length)) return null;
  const column = (name: string) => {
    if (Array.isArray(columns)) {
      const index = columns.indexOf(name);
      return rows.map((row) => Array.isArray(row) && index >= 0 ? row[index] as unknown : undefined);
    }
    return rows.map((row) => record(row) && Object.hasOwn(row, name) ? row[name] : undefined);
  };
  const labels = column(axis);
  if (!labels.every((value) => typeof value === "string" || finite(value))) return null;
  const series: Chart["series"] = [];
  for (const name of names) {
    if (typeof name !== "string") return null;
    const values = column(name);
    if (!values.every((value): value is number | null => value === null || finite(value))) return null;
    series.push({ name, values });
  }
  const points = series.flatMap(({ values }) => values.filter(finite));
  if (!points.length) return null;
  let min = Math.min(...points);
  let max = Math.max(...points);
  if (type === "bar" || spec.startAtZero !== false) {
    min = Math.min(0, min);
    max = Math.max(0, max);
  }
  if (Array.isArray(yDomain) && finite(yDomain[0]) && finite(yDomain[1]) && yDomain[0] <= min && yDomain[1] >= max) {
    [min, max] = [yDomain[0], yDomain[1]];
  }
  if (min === max) {
    const margin = Math.abs(min) * 0.1 || 1;
    min -= margin;
    max += margin;
  }
  if (!Number.isFinite(max - min) || max <= min) return null;
  return {
    title: typeof data.title === "string" ? data.title : names.join(" · "),
    description: typeof data.description === "string" ? data.description : "",
    type, axis, labels: labels.map(String), series, min, max, format: numberFormat(spec),
  };
}

export function readCharts(html: string): Chart[] | null {
  const template = document.createElement("template");
  template.innerHTML = html;
  const blocks = template.content.querySelectorAll('script[type="application/json" i][data-viz-chart]');
  if (!blocks.length || blocks.length > 8) return null;
  const charts: Chart[] = [];
  for (const block of blocks) {
    let data: unknown;
    try {
      data = JSON.parse(block.textContent ?? "");
    } catch {
      return null;
    }
    const entries = record(data) && Array.isArray(data.charts) ? data.charts : [data];
    if (entries.length + charts.length > 8) return null;
    for (const entry of entries) {
      const parsed = chart(entry);
      if (!parsed) return null;
      charts.push(parsed);
    }
  }
  return charts.length ? charts : null;
}
