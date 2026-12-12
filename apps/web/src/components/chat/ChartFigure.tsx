import { type PointerEvent, useLayoutEffect, useRef, useState } from "react";
import type { Chart } from "./visualizationChart";

const colors = [
  "text-blue-600 dark:text-blue-400", "text-orange-600 dark:text-orange-400",
  "text-emerald-600 dark:text-emerald-400", "text-purple-600 dark:text-purple-400",
  "text-pink-600 dark:text-pink-400", "text-cyan-600 dark:text-cyan-400",
  "text-amber-600 dark:text-amber-400", "text-indigo-600 dark:text-indigo-400",
];

export function ChartFigure({ chart }: { chart: Chart }) {
  const { labels, series, min, max, format } = chart;
  const host = useRef<HTMLElement>(null);
  const [width, setWidth] = useState(0);
  const [selected, setSelected] = useState(labels.length - 1);
  useLayoutEffect(() => {
    const element = host.current;
    if (!element) return;
    setWidth(Math.floor(element.clientWidth));
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setWidth(Math.floor(entry.contentRect.width));
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const bars = chart.type === "bar";
  const height = width < 400 ? 162 : 196;
  const ticks = Array.from({ length: 5 }, (_, index) => min + (max - min) * (index / 4));
  const tickText = ticks.map((value) => format.format(value));
  const left = Math.min(width * 0.32, 12 + Math.max(...tickText.map((text) => text.length)) * 7);
  const span = Math.max(1, width - left - 10);
  const step = span / (bars || labels.length === 1 ? labels.length : labels.length - 1);
  const start = left + (bars || labels.length === 1 ? step / 2 : 0);
  const position = (index: number) => start + index * step;
  const pick = (event: PointerEvent<SVGSVGElement>) => {
    const offset = event.clientX - event.currentTarget.getBoundingClientRect().left;
    setSelected(Math.max(0, Math.min(labels.length - 1, Math.round((offset - start) / step))));
  };
  const level = (value: number) => 12 + height * (1 - (value - min) / (max - min));
  const barWidth = (step * 0.75) / series.length;
  const labelStride = Math.ceil((labels.length - 1) / Math.max(1, Math.floor(span / 65))) || 1;
  const readout = series.map(({ name, values }) => {
    const value = values[selected];
    return { name, text: value == null ? "—" : format.format(value) };
  });

  return (
    <figure ref={host} className="min-w-0" data-chart={chart.type}>
      <figcaption>
        <div className="font-medium">{chart.title}</div>
        {chart.description ? <div className="mt-0.5 text-xs text-muted-foreground">{chart.description}</div> : null}
      </figcaption>
      <svg
        className="mt-3 block w-full cursor-crosshair touch-pan-y rounded-sm text-muted-foreground outline-offset-2 focus-visible:outline-2 focus-visible:outline-ring"
        height={height + 42}
        role="slider"
        tabIndex={0}
        aria-label={`${chart.title} · ${chart.axis}`}
        aria-valuemin={0}
        aria-valuemax={labels.length - 1}
        aria-valuenow={selected}
        aria-valuetext={[labels[selected], ...readout.map(({ name, text }) => `${name} ${text}`)].join(", ")}
        onPointerMove={pick}
        onPointerDown={pick}
        onKeyDown={(event) => {
          if (event.key === "Home") setSelected(0);
          else if (event.key === "End") setSelected(labels.length - 1);
          else if (event.key === "ArrowLeft" || event.key === "ArrowDown") setSelected(Math.max(0, selected - 1));
          else if (event.key === "ArrowRight" || event.key === "ArrowUp") setSelected(Math.min(labels.length - 1, selected + 1));
          else return;
          event.preventDefault();
          event.stopPropagation();
        }}
        fontSize={11}
        fill="currentColor"
      >
        {ticks.map((value, index) => (
          <g key={index} transform={`translate(0 ${level(value)})`}>
            <line x1={left} x2={left + span} stroke="currentColor" strokeOpacity={0.21} />
            <text x={left - 8} dy="0.35em" textAnchor="end">{tickText[index]}</text>
          </g>
        ))}
        {labels.map((label, index) => {
          const last = index === labels.length - 1;
          if (index && !last && (index % labelStride || (labels.length - 1 - index) * step < 50)) return null;
          const anchor = labels.length === 1 ? "middle" : last ? "end" : index === 0 ? "start" : "middle";
          return (
            <text key={index} x={position(index)} y={height + 32} textAnchor={anchor}>
              {label.length > 10 ? `${label.slice(0, 9)}…` : label}
            </text>
          );
        })}
        <line x1={position(selected)} x2={position(selected)} y1={12} y2={height + 12} stroke="currentColor" strokeDasharray="3 3" strokeOpacity={0.55} />
        {series.map(({ name, values }, seriesIndex) => (
          <g key={name} className={colors[seriesIndex]}>
            {bars ? null : (
              <path
                d={values.map((value, index) => value === null ? "" :
                  `${values[index - 1] == null ? "M" : "L"}${position(index)},${level(value)}`).join(" ")}
                fill="none" stroke="currentColor" strokeWidth={2} strokeLinejoin="round"
              />
            )}
            {values.map((value, index) => {
              if (value === null) return null;
              if (bars) {
                return (
                  <rect key={index} x={position(index) + (seriesIndex - series.length / 2) * barWidth}
                    y={level(Math.max(0, value))} width={barWidth * 0.94} height={Math.abs(level(0) - level(value))}
                    fill="currentColor" opacity={index === selected ? 1 : 0.72} />
                );
              }
              if (index !== selected && step < 12 && (values[index + 1] != null || values[index - 1] != null)) return null;
              return <circle key={index} cx={position(index)} cy={level(value)} r={index === selected ? 4.5 : 3} fill="currentColor" stroke="var(--background)" strokeWidth={1.25} />;
            })}
          </g>
        ))}
      </svg>
      <div className="mt-1 text-xs text-muted-foreground">{chart.axis} · <span className="font-medium text-foreground">{labels[selected]}</span></div>
      <div className="mt-1.5 grid gap-x-5 gap-y-1.5 text-xs" style={{ gridTemplateColumns: "repeat(auto-fit, minmax(min(100%, 14rem), 1fr))" }}>
        {readout.map(({ name, text }, index) => (
          <div key={name} className="flex items-center gap-2">
            <span className={`size-2 shrink-0 rounded-full bg-current ${colors[index]}`} />
            <span>{name}</span>
            <span className="ms-auto font-medium tabular-nums">{text}</span>
          </div>
        ))}
      </div>
    </figure>
  );
}
