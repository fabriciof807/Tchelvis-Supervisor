import React, { useRef, useState } from 'react';
import type { LoopDef } from '../types';

interface LoopFlowDiagramProps {
  loop: LoopDef;
  onSelectStage: (stageIdx: number) => void;
  onReorderStage?: (fromIdx: number, toIdx: number) => void;
}

interface DragState {
  fromIdx: number;
  startClientX: number;
  startClientY: number;
  offsetX: number;
  offsetY: number;
  currentX: number;
  currentY: number;
  isDragging: boolean;
  targetIdx: number;
}

export const LoopFlowDiagram: React.FC<LoopFlowDiagramProps> = ({
  loop,
  onSelectStage,
  onReorderStage,
}) => {
  const svgRef = useRef<SVGSVGElement | null>(null);
  const [drag, setDrag] = useState<DragState | null>(null);

  if (loop.stages.length === 0) {
    return (
      <div className="flex h-36 items-center justify-center rounded-lg border border-dashed border-zinc-300 text-sm text-zinc-500 dark:border-zinc-800 dark:text-zinc-400">
        Add a stage to preview the execution flow.
      </div>
    );
  }

  const NODE_W = 168;
  const NODE_H = 66;
  const GAP_X = 56;
  const START_X = 78;
  const BASE_Y = 34;
  const STRIDE = NODE_W + GAP_X;

  const indexById = new Map(loop.stages.map((s, i) => [s.id, i]));
  const nodeX = (idx: number) => START_X + idx * STRIDE;
  const doneX = nodeX(loop.stages.length);

  // Collect edges
  interface Edge {
    fromIdx: number;
    toIdx: number | 'done';
    label: string;
    kind: 'next' | 'pass' | 'retry' | 'fail';
  }

  const edges: Edge[] = [];
  loop.stages.forEach((st, idx) => {
    const pushTarget = (target: string | undefined, label: string, kind: Edge['kind']) => {
      if (!target) return;
      if (target === 'done') {
        edges.push({ fromIdx: idx, toIdx: 'done', label, kind });
      } else if (indexById.has(target)) {
        edges.push({ fromIdx: idx, toIdx: indexById.get(target)!, label, kind });
      }
    };

    if (st.is_gate) {
      pushTarget(st.on_pass || 'done', 'PASS', 'pass');
      pushTarget(st.on_fail, 'FAIL', 'fail');
    } else if (st.verdict_gate) {
      pushTarget(st.on_pass || 'done', 'PASS', 'pass');
      pushTarget(st.on_retry, 'RETRY', 'retry');
    } else {
      pushTarget(st.next || 'done', 'next', 'next');
    }
  });

  const backEdges = edges.filter(
    (e) => typeof e.toIdx === 'number' && e.toIdx <= e.fromIdx,
  );
  const svgWidth = doneX + 104;
  const svgHeight = BASE_Y + NODE_H + 34 + backEdges.length * 36;

  let backTrackIdx = 0;

  const clientToSvg = (clientX: number, clientY: number) => {
    const svg = svgRef.current;
    if (!svg) return { x: 0, y: 0 };
    const rect = svg.getBoundingClientRect();
    const scaleX = svgWidth / Math.max(1, rect.width);
    const scaleY = svgHeight / Math.max(1, rect.height);
    return {
      x: (clientX - rect.left) * scaleX,
      y: (clientY - rect.top) * scaleY,
    };
  };

  const computeTargetIdx = (centerX: number) => {
    const raw = Math.round((centerX - START_X - NODE_W / 2) / STRIDE);
    return Math.max(0, Math.min(loop.stages.length - 1, raw));
  };

  const handleNodePointerDown = (idx: number, e: React.PointerEvent<SVGGElement>) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    const pt = clientToSvg(e.clientX, e.clientY);
    const x = nodeX(idx);
    svgRef.current?.setPointerCapture(e.pointerId);
    setDrag({
      fromIdx: idx,
      startClientX: e.clientX,
      startClientY: e.clientY,
      offsetX: pt.x - x,
      offsetY: pt.y - BASE_Y,
      currentX: x,
      currentY: BASE_Y,
      isDragging: false,
      targetIdx: idx,
    });
  };

  const handleSvgPointerMove = (e: React.PointerEvent<SVGSVGElement>) => {
    if (!drag) return;
    const dist = Math.hypot(
      e.clientX - drag.startClientX,
      e.clientY - drag.startClientY,
    );
    const pt = clientToSvg(e.clientX, e.clientY);
    const nextX = pt.x - drag.offsetX;
    const nextY = pt.y - drag.offsetY;
    const isDragging = drag.isDragging || (Boolean(onReorderStage) && dist > 6);
    const targetIdx = isDragging ? computeTargetIdx(nextX + NODE_W / 2) : drag.fromIdx;
    setDrag({
      ...drag,
      currentX: nextX,
      currentY: nextY,
      isDragging,
      targetIdx,
    });
  };

  const handleSvgPointerUp = (e: React.PointerEvent<SVGSVGElement>) => {
    if (!drag) return;
    if (svgRef.current?.hasPointerCapture(e.pointerId)) {
      svgRef.current.releasePointerCapture(e.pointerId);
    }
    const { fromIdx, targetIdx, isDragging } = drag;
    setDrag(null);
    if (isDragging) {
      if (onReorderStage && targetIdx !== fromIdx) {
        onReorderStage(fromIdx, targetIdx);
      }
    } else {
      onSelectStage(fromIdx);
    }
  };

  const handleSvgPointerCancel = () => {
    setDrag(null);
  };

  // Compute drop line X when actively dragging to a different position
  let dropIndicatorX: number | null = null;
  if (drag?.isDragging && drag.targetIdx !== drag.fromIdx) {
    if (drag.targetIdx < drag.fromIdx) {
      dropIndicatorX = nodeX(drag.targetIdx) - GAP_X / 2;
    } else {
      dropIndicatorX = nodeX(drag.targetIdx) + NODE_W + GAP_X / 2;
    }
  }

  return (
    <div className="overflow-x-auto rounded-lg border border-zinc-200/80 bg-[#F8F9FB] p-3 dark:border-zinc-800/80 dark:bg-[#0B0E14]">
      <svg
        ref={svgRef}
        width={svgWidth}
        height={svgHeight}
        viewBox={`0 0 ${svgWidth} ${svgHeight}`}
        onPointerMove={handleSvgPointerMove}
        onPointerUp={handleSvgPointerUp}
        onPointerCancel={handleSvgPointerCancel}
        className="block touch-none select-none"
        role="img"
        aria-label={`Stage flow diagram for ${loop.name}`}
      >
        <defs>
          <marker
            id="arrow-next"
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#64748B" />
          </marker>
          <marker
            id="arrow-pass"
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#16A34A" />
          </marker>
          <marker
            id="arrow-retry"
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#D97706" />
          </marker>
          <marker
            id="arrow-fail"
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#DC2626" />
          </marker>
        </defs>

        {/* Start anchor */}
        <g>
          <circle
            cx={24}
            cy={BASE_Y + NODE_H / 2}
            r={12}
            className="fill-emerald-500/15 stroke-emerald-500"
            strokeWidth={1.5}
          />
          <circle cx={24} cy={BASE_Y + NODE_H / 2} r={4} fill="#16A34A" />
          <line
            x1={36}
            y1={BASE_Y + NODE_H / 2}
            x2={START_X - 4}
            y2={BASE_Y + NODE_H / 2}
            stroke="#64748B"
            strokeWidth={1.5}
            markerEnd="url(#arrow-next)"
          />
        </g>

        {/* Edges */}
        <g opacity={drag?.isDragging ? 0.45 : 1}>
          {edges.map((edge, idx) => {
            const fromCenterX = nodeX(edge.fromIdx) + NODE_W / 2;
            const fromRightX = nodeX(edge.fromIdx) + NODE_W;
            const midY = BASE_Y + NODE_H / 2;

            const stroke =
              edge.kind === 'pass'
                ? '#16A34A'
                : edge.kind === 'retry'
                  ? '#D97706'
                  : edge.kind === 'fail'
                    ? '#DC2626'
                    : '#64748B';
            const marker = `url(#arrow-${edge.kind})`;

            if (edge.toIdx === 'done') {
              const isLast = edge.fromIdx === loop.stages.length - 1;
              if (isLast) {
                return (
                  <g key={`e-${idx}`}>
                    <line
                      x1={fromRightX}
                      y1={midY}
                      x2={doneX - 4}
                      y2={midY}
                      stroke={stroke}
                      strokeWidth={1.6}
                      markerEnd={marker}
                    />
                    <text
                      x={(fromRightX + doneX) / 2}
                      y={midY - 8}
                      textAnchor="middle"
                      className="fill-zinc-500 font-mono text-[10px] font-medium dark:fill-zinc-400"
                    >
                      {edge.label}
                    </text>
                  </g>
                );
              }
              const topY = 12;
              const pathD = `M ${fromCenterX} ${BASE_Y} C ${fromCenterX} ${topY}, ${doneX + 34} ${topY}, ${doneX + 34} ${BASE_Y + 14}`;
              return (
                <g key={`e-${idx}`}>
                  <path
                    d={pathD}
                    fill="none"
                    stroke={stroke}
                    strokeWidth={1.5}
                    strokeDasharray="4 3"
                    markerEnd={marker}
                  />
                </g>
              );
            }

            if (edge.toIdx === edge.fromIdx + 1) {
              const targetLeftX = nodeX(edge.toIdx);
              return (
                <g key={`e-${idx}`}>
                  <line
                    x1={fromRightX}
                    y1={midY}
                    x2={targetLeftX - 4}
                    y2={midY}
                    stroke={stroke}
                    strokeWidth={1.6}
                    markerEnd={marker}
                  />
                  <text
                    x={(fromRightX + targetLeftX) / 2}
                    y={midY - 8}
                    textAnchor="middle"
                    className="font-mono text-[10px] font-medium"
                    fill={stroke}
                  >
                    {edge.label}
                  </text>
                </g>
              );
            }

            if (edge.toIdx > edge.fromIdx + 1) {
              const toCenterX = nodeX(edge.toIdx) + NODE_W / 2;
              const arcY = 10;
              const pathD = `M ${fromCenterX} ${BASE_Y} C ${fromCenterX} ${arcY}, ${toCenterX} ${arcY}, ${toCenterX} ${BASE_Y - 4}`;
              return (
                <g key={`e-${idx}`}>
                  <path
                    d={pathD}
                    fill="none"
                    stroke={stroke}
                    strokeWidth={1.5}
                    markerEnd={marker}
                  />
                </g>
              );
            }

            // Back-edge (retry / fail cycle)
            const lane = backTrackIdx++;
            const toCenterX = nodeX(edge.toIdx) + NODE_W / 2;
            const bottomY = BASE_Y + NODE_H;
            const dipY = bottomY + 32 + lane * 34;
            const pathD = `M ${fromCenterX} ${bottomY} C ${fromCenterX} ${dipY}, ${toCenterX} ${dipY}, ${toCenterX} ${bottomY + 4}`;
            return (
              <g key={`e-${idx}`}>
                <path
                  d={pathD}
                  fill="none"
                  stroke={stroke}
                  strokeWidth={1.6}
                  strokeDasharray="5 3"
                  markerEnd={marker}
                />
                <text
                  x={(fromCenterX + toCenterX) / 2}
                  y={dipY - 6}
                  textAnchor="middle"
                  className="font-mono text-[10px] font-semibold"
                  fill={stroke}
                >
                  ↺ {edge.label}
                </text>
              </g>
            );
          })}
        </g>

        {/* Drop insertion indicator */}
        {dropIndicatorX !== null && (
          <g pointerEvents="none">
            <line
              x1={dropIndicatorX}
              y1={BASE_Y - 10}
              x2={dropIndicatorX}
              y2={BASE_Y + NODE_H + 10}
              stroke="#3B82F6"
              strokeWidth={2.5}
              strokeLinecap="round"
            />
            <circle cx={dropIndicatorX} cy={BASE_Y - 10} r={3.5} fill="#3B82F6" />
            <circle cx={dropIndicatorX} cy={BASE_Y + NODE_H + 10} r={3.5} fill="#3B82F6" />
          </g>
        )}

        {/* Stage Nodes (render non-dragged first, dragged node last so it sits on top) */}
        {loop.stages.map((st, idx) => {
          const isBeingDragged = drag?.isDragging && drag.fromIdx === idx;
          if (isBeingDragged) {
            return (
              <g key={`ghost-slot-${st.id}`} transform={`translate(${nodeX(idx)}, ${BASE_Y})`}>
                <rect
                  width={NODE_W}
                  height={NODE_H}
                  rx={10}
                  className="fill-blue-500/[0.04] stroke-blue-500/40"
                  strokeWidth={1.5}
                  strokeDasharray="5 4"
                />
              </g>
            );
          }

          const x = nodeX(idx);
          const isGate = st.is_gate;
          return (
            <g
              key={st.id}
              transform={`translate(${x}, ${BASE_Y})`}
              onPointerDown={(e) => handleNodePointerDown(idx, e)}
              className={onReorderStage ? 'cursor-grab active:cursor-grabbing' : 'cursor-pointer'}
            >
              <rect
                width={NODE_W}
                height={NODE_H}
                rx={10}
                className={
                  isGate
                    ? 'fill-white stroke-amber-500/70 transition-colors hover:stroke-amber-500 dark:fill-[#151A26] dark:stroke-amber-400/50'
                    : 'fill-white stroke-blue-500/50 transition-colors hover:stroke-blue-500 dark:fill-[#151A26] dark:stroke-blue-400/40'
                }
                strokeWidth={1.5}
              />
              {/* Subtle drag grip dots */}
              {onReorderStage && (
                <g className="fill-zinc-300 dark:fill-zinc-600" opacity={0.9}>
                  <circle cx={NODE_W - 18} cy={14} r={1.2} />
                  <circle cx={NODE_W - 13} cy={14} r={1.2} />
                  <circle cx={NODE_W - 18} cy={19} r={1.2} />
                  <circle cx={NODE_W - 13} cy={19} r={1.2} />
                  <circle cx={NODE_W - 18} cy={24} r={1.2} />
                  <circle cx={NODE_W - 13} cy={24} r={1.2} />
                </g>
              )}
              <text
                x={12}
                y={22}
                className="font-mono text-[10px] font-medium uppercase tracking-wide"
                fill={isGate ? '#D97706' : '#3B82F6'}
              >
                {isGate ? 'Command Gate' : `Role · ${st.role}`}
              </text>
              <text
                x={12}
                y={42}
                className="fill-zinc-900 font-display text-[13px] font-semibold dark:fill-zinc-100"
              >
                {st.id.length > 17 ? `${st.id.slice(0, 16)}…` : st.id}
              </text>
              <text
                x={12}
                y={57}
                className="fill-zinc-500 font-mono text-[10px] dark:fill-zinc-400"
              >
                {isGate
                  ? `${st.checks.length || 1} check(s)`
                  : st.verdict_gate
                    ? 'verdict gate'
                    : st.edits
                      ? 'edits workspace'
                      : 'read-only'}
              </text>
            </g>
          );
        })}

        {/* Terminal Done node */}
        <g transform={`translate(${doneX}, ${BASE_Y + 15})`}>
          <rect
            width={72}
            height={36}
            rx={18}
            className="fill-emerald-500/10 stroke-emerald-500/70"
            strokeWidth={1.5}
          />
          <text
            x={36}
            y={22}
            textAnchor="middle"
            className="fill-emerald-600 font-display text-[12px] font-semibold dark:fill-emerald-400"
          >
            Done
          </text>
        </g>

        {/* Actively dragged floating stage node on top */}
        {drag?.isDragging &&
          loop.stages[drag.fromIdx] &&
          (() => {
            const st = loop.stages[drag.fromIdx];
            const isGate = st.is_gate;
            return (
              <g
                transform={`translate(${drag.currentX}, ${drag.currentY})`}
                pointerEvents="none"
              >
                <rect
                  width={NODE_W}
                  height={NODE_H}
                  rx={10}
                  className="fill-white stroke-blue-500 dark:fill-[#1A2133] dark:stroke-blue-400"
                  strokeWidth={2}
                />
                <text
                  x={12}
                  y={22}
                  className="font-mono text-[10px] font-medium uppercase tracking-wide"
                  fill={isGate ? '#D97706' : '#3B82F6'}
                >
                  {isGate ? 'Command Gate' : `Role · ${st.role}`}
                </text>
                <text
                  x={12}
                  y={42}
                  className="fill-zinc-900 font-display text-[13px] font-semibold dark:fill-zinc-100"
                >
                  {st.id.length > 17 ? `${st.id.slice(0, 16)}…` : st.id}
                </text>
                <text
                  x={12}
                  y={57}
                  className="fill-blue-600 font-mono text-[10px] font-medium dark:fill-blue-400"
                >
                  Move to slot #{drag.targetIdx + 1}
                </text>
              </g>
            );
          })()}
      </svg>
    </div>
  );
};
