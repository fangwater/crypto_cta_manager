import { LineChart } from 'echarts/charts'
import { DataZoomComponent, GridComponent, MarkLineComponent, TooltipComponent } from 'echarts/components'
import * as echarts from 'echarts/core'
import { CanvasRenderer } from 'echarts/renderers'
import { useEffect, useRef } from 'react'
import { money, UI_FONT_SANS } from '../../src/format'
import { labelKinds, time, type NavLabel } from './data'

echarts.use([LineChart, DataZoomComponent, GridComponent, MarkLineComponent, TooltipComponent, CanvasRenderer])

export interface Line { name: string; color: string; data: [number, number][]; width: number; dashed?: boolean }

const escape = (text: string) => text.replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`)
/** Only what precedes a colon; the whole text is in the tooltip and the table. */
const short = (text: string) => {
  const head = text.split(/[：:]/)[0]
  return head.length > 14 ? `${head.slice(0, 13)}…` : head
}

/** A series of its own, so labels stay when curves are hidden. */
const labelSeries = (labels: NavLabel[], [start, end]: [number, number]) => ({
  name: '标签', type: 'line' as const, data: [], tooltip: { show: false },
  markLine: {
    symbol: 'none', animation: false,
    tooltip: {
      show: true, trigger: 'item' as const,
      formatter: (item: { dataIndex: number }) => {
        const label = labels[item.dataIndex]
        return label ? `${time(label.ts_ms)} · ${labelKinds[label.kind].name}<br/>${escape(label.text)}` : ''
      },
    },
    // Neighbouring labels would cover each other, so their heights alternate.
    data: labels.map((label, index) => ({
      xAxis: label.ts_ms,
      lineStyle: { color: labelKinds[label.kind].color, type: 'dashed' as const, width: 1.4 },
      label: {
        formatter: short(label.text), position: 'insideEndTop' as const, rotate: 0,
        // Text near the right edge goes to the left of its line, or it is cut off.
        align: label.ts_ms > start + (end - start) * 0.75 ? 'right' as const : 'left' as const, distance: [4, -14 - index % 4 * 17],
        color: labelKinds[label.kind].color, fontSize: 11, backgroundColor: 'rgba(255,255,255,0.85)', padding: [1, 3],
      },
    })),
  },
})

export function Chart({ lines, label, labels }: { lines: Line[]; label: string; labels: NavLabel[] }) {
  const element = useRef<HTMLDivElement>(null)
  const chart = useRef<echarts.ECharts | null>(null)

  useEffect(() => {
    if (!element.current) return
    const instance = echarts.init(element.current)
    chart.current = instance
    const observer = new ResizeObserver(() => instance.resize())
    observer.observe(element.current)
    return () => {
      observer.disconnect()
      instance.dispose()
      chart.current = null
    }
  }, [])

  useEffect(() => {
    const points = lines[0]?.data
    chart.current?.setOption({
      animation: false,
      textStyle: { fontFamily: UI_FONT_SANS },
      grid: { left: 70, right: 24, top: 20, bottom: 74 },
      tooltip: {
        trigger: 'axis', confine: true, backgroundColor: 'rgba(255,255,255,0.97)', borderColor: '#d7dbe2',
        textStyle: { color: '#20252d', fontSize: 12 },
        axisPointer: { type: 'line', lineStyle: { color: '#8993a4', type: 'dashed' } },
        valueFormatter: (value: unknown) => money(Number(value)),
      },
      xAxis: {
        type: 'time', boundaryGap: false, axisLine: { lineStyle: { color: '#d7dbe2' } }, axisTick: { show: false }, splitLine: { show: false },
        axisLabel: { color: '#697386', hideOverlap: true, formatter: (value: number) => time(value).slice(5).replace(' ', '\n') },
        axisPointer: { label: { formatter: (p: { value: unknown }) => time(Number(p.value)) } },
      },
      yAxis: {
        type: 'value', scale: true, axisLine: { show: false }, axisTick: { show: false }, splitLine: { lineStyle: { color: '#edf0f4' } },
        axisLabel: { color: '#697386', formatter: (value: number) => money(value) },
      },
      dataZoom: [
        { type: 'inside', filterMode: 'none' },
        {
          type: 'slider', height: 24, bottom: 20, borderColor: '#dfe3e8', backgroundColor: '#f5f6f8', fillerColor: 'rgba(31, 122, 104, 0.12)',
          handleStyle: { color: '#ffffff', borderColor: '#1f7a68' }, moveHandleStyle: { color: '#8ab7ad' },
          dataBackground: { lineStyle: { color: '#9aa4b2' }, areaStyle: { color: '#dfe3e8' } },
          selectedDataBackground: { lineStyle: { color: '#1f7a68' }, areaStyle: { color: '#b9d9d1' } },
          textStyle: { color: '#697386', fontSize: 10 }, labelFormatter: (value: number) => time(value).slice(5),
        },
      ],
      series: [...lines.map(line => ({
        name: line.name, type: 'line' as const, data: line.data, showSymbol: false, sampling: 'lttb' as const,
        lineStyle: { width: line.width, color: line.color, type: line.dashed ? 'dashed' as const : 'solid' as const },
        itemStyle: { color: line.color }, emphasis: { focus: 'series' as const },
      })), labelSeries(labels, [points?.[0]?.[0] ?? 0, points?.at(-1)?.[0] ?? 0])],
    }, true)
  }, [lines, labels])

  return <div ref={element} className="pnl-chart" role="img" aria-label={label} />
}
