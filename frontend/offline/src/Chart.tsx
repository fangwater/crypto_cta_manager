import { LineChart } from 'echarts/charts'
import { DataZoomComponent, GridComponent, TooltipComponent } from 'echarts/components'
import * as echarts from 'echarts/core'
import { CanvasRenderer } from 'echarts/renderers'
import { useEffect, useRef } from 'react'
import { money, UI_FONT_SANS } from '../../src/format'
import { time } from './data'

echarts.use([LineChart, DataZoomComponent, GridComponent, TooltipComponent, CanvasRenderer])

export interface Line { name: string; color: string; data: [number, number][]; width: number; dashed?: boolean }

export function Chart({ lines, label }: { lines: Line[]; label: string }) {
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
      series: lines.map(line => ({
        name: line.name, type: 'line', data: line.data, showSymbol: false, sampling: 'lttb',
        lineStyle: { width: line.width, color: line.color, type: line.dashed ? 'dashed' : 'solid' },
        itemStyle: { color: line.color }, emphasis: { focus: 'series' },
      })),
    }, true)
  }, [lines])

  return <div ref={element} className="pnl-chart" role="img" aria-label={label} />
}
