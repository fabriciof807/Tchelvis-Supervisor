import React, { useMemo, useRef, useState } from 'react';
import { AlertTriangle, RotateCcw, ZoomIn, ZoomOut } from 'lucide-react';
import { getTicketStatusMeta, isCompleteStatus } from '../themes';
import type { TicketRecord } from '../types';

interface TicketDagViewProps {
  tickets: TicketRecord[];
  selectedTicketId: string | null;
  cycles: string[][];
  onSelectTicket: (id: string) => void;
  onAddDependency?: (blockerId: string, blockedId: string) => Promise<void> | void;
  onRemoveDependency?: (blockerId: string, blockedId: string) => Promise<void> | void;
}

type InteractionState =
  | {
      kind: 'node';
      id: string;
      startClientX: number;
      startClientY: number;
      origX: number;
      origY: number;
      moved: boolean;
    }
  | {
      kind: 'pan';
      startClientX: number;
      startClientY: number;
      origPanX: number;
      origPanY: number;
    }
  | {
      kind: 'link';
      sourceId: string;
      cursorX: number;
      cursorY: number;
      hoveredTargetId: string | null;
    }
  | null;

export const TicketDagView: React.FC<TicketDagViewProps> = ({
  tickets,
  selectedTicketId,
  cycles,
  onSelectTicket,
  onAddDependency,
  onRemoveDependency,
}) => {
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [onlyLinked, setOnlyLinked] = useState(false);
  const [manualPositions, setManualPositions] = useState<
    Record<string, { x: number; y: number }>
  >({});
  const [interaction, setInteraction] = useState<InteractionState>(null);
  const [hoveredEdgeKey, setHoveredEdgeKey] = useState<string | null>(null);
  const svgRef = useRef<SVGSVGElement | null>(null);

  const layout = useMemo(() => {
    const byId = new Map(tickets.map((t) => [t.id, t]));
    const dependentsCount = new Map<string, number>();
    for (const t of tickets) {
      for (const dep of t.blocked_by) {
        if (byId.has(dep)) {
          dependentsCount.set(dep, (dependentsCount.get(dep) || 0) + 1);
        }
      }
    }

    const visibleTickets = onlyLinked
      ? tickets.filter(
          (t) =>
            t.blocked_by.some((d) => byId.has(d)) || (dependentsCount.get(t.id) || 0) > 0,
        )
      : tickets;

    const visibleById = new Map(visibleTickets.map((t) => [t.id, t]));

    // Compute topological depth (with cycle guard)
    const depthMemo = new Map<string, number>();
    const visiting = new Set<string>();

    const getDepth = (id: string): number => {
      if (depthMemo.has(id)) return depthMemo.get(id)!;
      if (visiting.has(id)) return 0;
      visiting.add(id);
      const t = visibleById.get(id);
      let maxParent = -1;
      if (t) {
        for (const dep of t.blocked_by) {
          if (visibleById.has(dep) && !visiting.has(dep)) {
            maxParent = Math.max(maxParent, getDepth(dep));
          }
        }
      }
      visiting.delete(id);
      const depth = maxParent + 1;
      depthMemo.set(id, depth);
      return depth;
    };

    const layers = new Map<number, TicketRecord[]>();
    for (const t of visibleTickets) {
      const d = getDepth(t.id);
      const list = layers.get(d) || [];
      list.push(t);
      layers.set(d, list);
    }

    const NODE_W = 228;
    const NODE_H = 74;
    const GAP_X = 82;
    const GAP_Y = 22;
    const PAD = 36;

    const autoPositions = new Map<string, { x: number; y: number }>();
    const sortedDepths = Array.from(layers.keys()).sort((a, b) => a - b);
    let maxColHeight = 0;

    sortedDepths.forEach((depth, colIdx) => {
      const colTickets = layers.get(depth) || [];
      colTickets.sort((a, b) => a.id.localeCompare(b.id));
      const x = PAD + colIdx * (NODE_W + GAP_X);
      colTickets.forEach((t, rowIdx) => {
        const y = PAD + rowIdx * (NODE_H + GAP_Y);
        autoPositions.set(t.id, { x, y });
      });
      maxColHeight = Math.max(
        maxColHeight,
        PAD * 2 + colTickets.length * NODE_H + Math.max(0, colTickets.length - 1) * GAP_Y,
      );
    });

    // Merge automatic positions with manual user-dragged coordinates
    const positions = new Map<string, { x: number; y: number }>();
    let maxX = Math.max(
      760,
      PAD * 2 + sortedDepths.length * NODE_W + Math.max(0, sortedDepths.length - 1) * GAP_X,
    );
    let maxY = Math.max(420, maxColHeight);

    for (const t of visibleTickets) {
      const pos = manualPositions[t.id] || autoPositions.get(t.id) || { x: PAD, y: PAD };
      positions.set(t.id, pos);
      maxX = Math.max(maxX, pos.x + NODE_W + 80);
      maxY = Math.max(maxY, pos.y + NODE_H + 80);
    }

    const edges: Array<{
      key: string;
      fromId: string;
      toId: string;
      satisfied: boolean;
      inCycle: boolean;
    }> = [];

    const cycleNodes = new Set(cycles.flat());
    for (const t of visibleTickets) {
      for (const depId of t.blocked_by) {
        const dep = visibleById.get(depId);
        if (!dep) continue;
        edges.push({
          key: `${depId}=>${t.id}`,
          fromId: depId,
          toId: t.id,
          satisfied: isCompleteStatus(dep.status),
          inCycle: cycleNodes.has(depId) && cycleNodes.has(t.id),
        });
      }
    }

    return {
      visibleTickets,
      visibleById,
      positions,
      edges,
      width: maxX,
      height: maxY,
      NODE_W,
      NODE_H,
      linkedEdgeCount: edges.length,
    };
  }, [tickets, cycles, onlyLinked, manualPositions]);

  const hasCustomLayout = Object.keys(manualPositions).length > 0 || pan.x !== 0 || pan.y !== 0 || zoom !== 1;

  // Convert screen client coordinates into graph world coordinates (accounting for zoom & pan)
  const clientToGraph = (clientX: number, clientY: number) => {
    const svg = svgRef.current;
    if (!svg) return { x: 0, y: 0 };
    const rect = svg.getBoundingClientRect();
    return {
      x: (clientX - rect.left - pan.x) / zoom,
      y: (clientY - rect.top - pan.y) / zoom,
    };
  };

  const findNodeAt = (gx: number, gy: number, excludeId?: string): string | null => {
    for (const t of layout.visibleTickets) {
      if (t.id === excludeId) continue;
      const pos = layout.positions.get(t.id);
      if (!pos) continue;
      if (
        gx >= pos.x - 10 &&
        gx <= pos.x + layout.NODE_W + 10 &&
        gy >= pos.y - 8 &&
        gy <= pos.y + layout.NODE_H + 8
      ) {
        return t.id;
      }
    }
    return null;
  };

  const handleCanvasPointerDown = (e: React.PointerEvent<SVGSVGElement>) => {
    if (e.button !== 0) return;
    svgRef.current?.setPointerCapture(e.pointerId);
    setInteraction({
      kind: 'pan',
      startClientX: e.clientX,
      startClientY: e.clientY,
      origPanX: pan.x,
      origPanY: pan.y,
    });
  };

  const handleNodePointerDown = (id: string, e: React.PointerEvent<SVGGElement>) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    const pos = layout.positions.get(id);
    if (!pos) return;
    svgRef.current?.setPointerCapture(e.pointerId);
    setInteraction({
      kind: 'node',
      id,
      startClientX: e.clientX,
      startClientY: e.clientY,
      origX: pos.x,
      origY: pos.y,
      moved: false,
    });
  };

  const handlePortPointerDown = (sourceId: string, e: React.PointerEvent<SVGGElement>) => {
    if (e.button !== 0 || !onAddDependency) return;
    e.stopPropagation();
    const pt = clientToGraph(e.clientX, e.clientY);
    svgRef.current?.setPointerCapture(e.pointerId);
    setInteraction({
      kind: 'link',
      sourceId,
      cursorX: pt.x,
      cursorY: pt.y,
      hoveredTargetId: null,
    });
  };

  const handleSvgPointerMove = (e: React.PointerEvent<SVGSVGElement>) => {
    if (!interaction) return;

    if (interaction.kind === 'pan') {
      setPan({
        x: interaction.origPanX + (e.clientX - interaction.startClientX),
        y: interaction.origPanY + (e.clientY - interaction.startClientY),
      });
      return;
    }

    if (interaction.kind === 'node') {
      const dxScreen = e.clientX - interaction.startClientX;
      const dyScreen = e.clientY - interaction.startClientY;
      const moved = interaction.moved || Math.hypot(dxScreen, dyScreen) > 5;
      if (!moved) return;
      const nextX = Math.max(12, interaction.origX + dxScreen / zoom);
      const nextY = Math.max(12, interaction.origY + dyScreen / zoom);
      setManualPositions((prev) => ({
        ...prev,
        [interaction.id]: { x: nextX, y: nextY },
      }));
      if (!interaction.moved) {
        setInteraction({ ...interaction, moved: true });
      }
      return;
    }

    if (interaction.kind === 'link') {
      const pt = clientToGraph(e.clientX, e.clientY);
      const hoveredTargetId = findNodeAt(pt.x, pt.y, interaction.sourceId);
      setInteraction({
        ...interaction,
        cursorX: pt.x,
        cursorY: pt.y,
        hoveredTargetId,
      });
    }
  };

  const handleSvgPointerUp = (e: React.PointerEvent<SVGSVGElement>) => {
    if (!interaction) return;
    if (svgRef.current?.hasPointerCapture(e.pointerId)) {
      svgRef.current.releasePointerCapture(e.pointerId);
    }

    if (interaction.kind === 'node' && !interaction.moved) {
      onSelectTicket(interaction.id);
    } else if (
      interaction.kind === 'link' &&
      interaction.hoveredTargetId &&
      onAddDependency
    ) {
      const targetTicket = layout.visibleById.get(interaction.hoveredTargetId);
      if (targetTicket && !targetTicket.blocked_by.includes(interaction.sourceId)) {
        void onAddDependency(interaction.sourceId, interaction.hoveredTargetId);
      }
    }

    setInteraction(null);
  };

  const handleResetLayout = () => {
    setManualPositions({});
    setPan({ x: 0, y: 0 });
    setZoom(1);
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      {/* DAG Controls Bar */}
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-zinc-200/80 px-4 py-2 text-xs dark:border-zinc-800/80">
        <div className="flex flex-wrap items-center gap-4 text-zinc-500 dark:text-zinc-400">
          <span className="tabular-nums">
            {layout.visibleTickets.length} nodes · {layout.linkedEdgeCount} edges
          </span>
          <label className="flex cursor-pointer items-center gap-1.5 text-zinc-700 dark:text-zinc-300">
            <input
              type="checkbox"
              checked={onlyLinked}
              onChange={(e) => setOnlyLinked(e.target.checked)}
              className="rounded border-zinc-300 dark:border-zinc-700"
            />
            Connected only
          </label>
          <span className="hidden text-zinc-400 dark:text-zinc-500 xl:inline">
            Drag nodes to move · Drag right dot to link · Click edge to unlink
          </span>
        </div>

        <div className="flex items-center gap-1">
          {hasCustomLayout && (
            <button
              type="button"
              onClick={handleResetLayout}
              className="mr-1 inline-flex cursor-pointer items-center gap-1 whitespace-nowrap rounded-md border border-zinc-200 px-2 py-1 text-[11px] font-medium text-zinc-600 transition-colors hover:bg-zinc-100 hover:text-zinc-900 dark:border-zinc-700 dark:text-zinc-300 dark:hover:bg-white/[0.06]"
              title="Reset manual node positions and viewport"
            >
              <RotateCcw className="h-3 w-3" />
              Auto-layout
            </button>
          )}
          <button
            type="button"
            onClick={() => setZoom((z) => Math.max(0.55, Number((z - 0.15).toFixed(2))))}
            className="cursor-pointer rounded-md p-1.5 text-zinc-500 hover:bg-zinc-100 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-white/[0.06] dark:hover:text-zinc-100"
            title="Zoom out"
          >
            <ZoomOut className="h-3.5 w-3.5" />
          </button>
          <span className="w-11 text-center font-mono text-[11px] text-zinc-500 tabular-nums dark:text-zinc-400">
            {Math.round(zoom * 100)}%
          </span>
          <button
            type="button"
            onClick={() => setZoom((z) => Math.min(1.5, Number((z + 0.15).toFixed(2))))}
            className="cursor-pointer rounded-md p-1.5 text-zinc-500 hover:bg-zinc-100 hover:text-zinc-900 dark:text-zinc-400 dark:hover:bg-white/[0.06] dark:hover:text-zinc-100"
            title="Zoom in"
          >
            <ZoomIn className="h-3.5 w-3.5" />
          </button>
        </div>
      </div>

      {cycles.length > 0 && (
        <div className="flex items-center gap-2 border-b border-amber-500/30 bg-amber-500/10 px-4 py-2 text-xs text-amber-700 dark:text-amber-300">
          <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
          <span>
            DAG cycle detected: <span className="font-mono">{cycles[0].join(' → ')}</span>
            {cycles.length > 1 ? ` (+${cycles.length - 1} more)` : ''}
          </span>
        </div>
      )}

      {/* Interactive Pan/Zoom/Drag SVG Canvas */}
      <div className="relative min-h-0 flex-1 overflow-hidden bg-[#F4F6F9] dark:bg-[#090C11]">
        {layout.visibleTickets.length === 0 ? (
          <div className="flex h-full items-center justify-center p-8 text-sm text-zinc-500 dark:text-zinc-400">
            No tickets match the current DAG filter.
          </div>
        ) : (
          <svg
            ref={svgRef}
            onPointerDown={handleCanvasPointerDown}
            onPointerMove={handleSvgPointerMove}
            onPointerUp={handleSvgPointerUp}
            onPointerCancel={() => setInteraction(null)}
            className={`h-full w-full touch-none select-none ${
              interaction?.kind === 'pan'
                ? 'cursor-grabbing'
                : interaction?.kind === 'link'
                  ? 'cursor-crosshair'
                  : 'cursor-grab'
            }`}
            role="img"
            aria-label="Interactive ticket dependency DAG"
          >
            <defs>
              <pattern
                id="dag-dot-grid"
                width={24 * zoom}
                height={24 * zoom}
                patternUnits="userSpaceOnUse"
                patternTransform={`translate(${pan.x % (24 * zoom)}, ${pan.y % (24 * zoom)})`}
              >
                <circle
                  cx={1}
                  cy={1}
                  r={1}
                  className="fill-zinc-300/70 dark:fill-zinc-800/90"
                />
              </pattern>
              <marker
                id="dag-arrow-done"
                viewBox="0 0 10 10"
                refX="8"
                refY="5"
                markerWidth="6"
                markerHeight="6"
                orient="auto"
              >
                <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#16A34A" />
              </marker>
              <marker
                id="dag-arrow-wait"
                viewBox="0 0 10 10"
                refX="8"
                refY="5"
                markerWidth="6"
                markerHeight="6"
                orient="auto"
              >
                <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#D97706" />
              </marker>
              <marker
                id="dag-arrow-cycle"
                viewBox="0 0 10 10"
                refX="8"
                refY="5"
                markerWidth="6"
                markerHeight="6"
                orient="auto"
              >
                <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#DC2626" />
              </marker>
              <marker
                id="dag-arrow-link"
                viewBox="0 0 10 10"
                refX="8"
                refY="5"
                markerWidth="6"
                markerHeight="6"
                orient="auto"
              >
                <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#3B82F6" />
              </marker>
            </defs>

            {/* Subtle dot background */}
            <rect width="100%" height="100%" fill="url(#dag-dot-grid)" />

            {/* World transform group */}
            <g transform={`translate(${pan.x}, ${pan.y}) scale(${zoom})`}>
              {/* Existing Dependency Edges */}
              {layout.edges.map((e) => {
                const from = layout.positions.get(e.fromId);
                const to = layout.positions.get(e.toId);
                if (!from || !to) return null;
                const x1 = from.x + layout.NODE_W;
                const y1 = from.y + layout.NODE_H / 2;
                const x2 = to.x - 4;
                const y2 = to.y + layout.NODE_H / 2;
                const dx = Math.max(44, Math.abs(x2 - x1) * 0.45);
                const d = `M ${x1} ${y1} C ${x1 + dx} ${y1}, ${x2 - dx} ${y2}, ${x2} ${y2}`;
                const midX = (x1 + x2) / 2;
                const midY = (y1 + y2) / 2;
                const isHovered = hoveredEdgeKey === e.key;
                const isRelated =
                  selectedTicketId === e.fromId || selectedTicketId === e.toId;
                const stroke = isHovered
                  ? '#DC2626'
                  : e.inCycle
                    ? '#DC2626'
                    : e.satisfied
                      ? '#16A34A'
                      : '#D97706';
                const marker =
                  isHovered || e.inCycle
                    ? 'url(#dag-arrow-cycle)'
                    : e.satisfied
                      ? 'url(#dag-arrow-done)'
                      : 'url(#dag-arrow-wait)';
                return (
                  <g
                    key={e.key}
                    onMouseEnter={() => onRemoveDependency && setHoveredEdgeKey(e.key)}
                    onMouseLeave={() => setHoveredEdgeKey((k) => (k === e.key ? null : k))}
                    onPointerDown={(ev) => {
                      if (!onRemoveDependency) return;
                      ev.stopPropagation();
                    }}
                    onClick={(ev) => {
                      if (!onRemoveDependency) return;
                      ev.stopPropagation();
                      setHoveredEdgeKey(null);
                      void onRemoveDependency(e.fromId, e.toId);
                    }}
                    className={onRemoveDependency ? 'cursor-pointer' : undefined}
                  >
                    {/* Wide transparent hit area for easy edge clicking */}
                    <path d={d} fill="none" stroke="transparent" strokeWidth={14} />
                    <path
                      d={d}
                      fill="none"
                      stroke={stroke}
                      strokeWidth={isHovered ? 2.6 : isRelated ? 2.2 : 1.5}
                      strokeOpacity={
                        isHovered ? 1 : selectedTicketId && !isRelated ? 0.32 : 0.85
                      }
                      strokeDasharray={e.satisfied || isHovered ? undefined : '5 3'}
                      markerEnd={marker}
                    />
                    {isHovered && onRemoveDependency && (
                      <g transform={`translate(${midX}, ${midY})`}>
                        <rect
                          x={-30}
                          y={-11}
                          width={60}
                          height={22}
                          rx={6}
                          fill="#DC2626"
                        />
                        <text
                          x={0}
                          y={4}
                          textAnchor="middle"
                          className="fill-white font-sans text-[10px] font-semibold"
                        >
                          × Unlink
                        </text>
                      </g>
                    )}
                  </g>
                );
              })}

              {/* Live Linking Preview Curve */}
              {interaction?.kind === 'link' &&
                (() => {
                  const from = layout.positions.get(interaction.sourceId);
                  if (!from) return null;
                  const x1 = from.x + layout.NODE_W;
                  const y1 = from.y + layout.NODE_H / 2;
                  const targetPos = interaction.hoveredTargetId
                    ? layout.positions.get(interaction.hoveredTargetId)
                    : null;
                  const x2 = targetPos ? targetPos.x - 4 : interaction.cursorX;
                  const y2 = targetPos
                    ? targetPos.y + layout.NODE_H / 2
                    : interaction.cursorY;
                  const dx = Math.max(44, Math.abs(x2 - x1) * 0.45);
                  const d = `M ${x1} ${y1} C ${x1 + dx} ${y1}, ${x2 - dx} ${y2}, ${x2} ${y2}`;
                  return (
                    <path
                      d={d}
                      fill="none"
                      stroke="#3B82F6"
                      strokeWidth={2.2}
                      strokeDasharray="6 4"
                      markerEnd="url(#dag-arrow-link)"
                      pointerEvents="none"
                    />
                  );
                })()}

              {/* Ticket Nodes */}
              {layout.visibleTickets.map((t) => {
                const pos = layout.positions.get(t.id);
                if (!pos) return null;
                const isSel = selectedTicketId === t.id;
                const isLinkTarget =
                  interaction?.kind === 'link' && interaction.hoveredTargetId === t.id;
                const isDraggingThis =
                  interaction?.kind === 'node' &&
                  interaction.id === t.id &&
                  interaction.moved;
                const meta = getTicketStatusMeta(t.status);

                return (
                  <g
                    key={t.id}
                    transform={`translate(${pos.x}, ${pos.y})`}
                    onPointerDown={(e) => handleNodePointerDown(t.id, e)}
                    className={
                      isDraggingThis
                        ? 'cursor-grabbing'
                        : 'cursor-grab active:cursor-grabbing'
                    }
                  >
                    <rect
                      width={layout.NODE_W}
                      height={layout.NODE_H}
                      rx={10}
                      className={
                        isLinkTarget
                          ? 'fill-blue-500/10 stroke-blue-500 dark:fill-blue-500/15 dark:stroke-blue-400'
                          : isSel
                            ? 'fill-white stroke-blue-500 dark:fill-[#181F2E] dark:stroke-blue-400'
                            : 'fill-white stroke-zinc-200 hover:stroke-zinc-400 dark:fill-[#121620] dark:stroke-zinc-800 dark:hover:stroke-zinc-600'
                      }
                      strokeWidth={isSel || isLinkTarget ? 2 : 1.25}
                    />

                    {/* Input port indicator (left edge, highlights when linking) */}
                    {interaction?.kind === 'link' && interaction.sourceId !== t.id && (
                      <circle
                        cx={0}
                        cy={layout.NODE_H / 2}
                        r={isLinkTarget ? 6 : 4.5}
                        className={
                          isLinkTarget
                            ? 'fill-blue-500 stroke-white dark:stroke-[#121620]'
                            : 'fill-zinc-300 stroke-white dark:fill-zinc-600 dark:stroke-[#121620]'
                        }
                        strokeWidth={1.5}
                      />
                    )}

                    {/* Status label + ID */}
                    <text
                      x={12}
                      y={22}
                      className="fill-zinc-900 font-mono text-[11px] font-semibold dark:fill-zinc-100"
                    >
                      {t.id.length > 19 ? `${t.id.slice(0, 18)}…` : t.id}
                    </text>
                    <text
                      x={layout.NODE_W - 14}
                      y={22}
                      textAnchor="end"
                      className="font-sans text-[10px] font-medium"
                      fill={meta.strokeColor}
                    >
                      {meta.label}
                    </text>

                    {/* Title */}
                    <text
                      x={12}
                      y={43}
                      className="fill-zinc-700 font-sans text-[12px] dark:fill-zinc-300"
                    >
                      {t.title.length > 29 ? `${t.title.slice(0, 28)}…` : t.title}
                    </text>

                    {/* Subtle metadata footer */}
                    <text
                      x={12}
                      y={60}
                      className="fill-zinc-400 font-mono text-[10px] dark:fill-zinc-500"
                    >
                      {t.feature} · {t.workflow || 'default'}
                    </text>

                    {/* Output Dependency Link Handle (right edge) */}
                    {onAddDependency && (
                      <g
                        transform={`translate(${layout.NODE_W}, ${layout.NODE_H / 2})`}
                        onPointerDown={(e) => handlePortPointerDown(t.id, e)}
                        className="cursor-crosshair"
                      >
                        <circle r={11} fill="transparent" />
                        <circle
                          r={4.5}
                          className="fill-white stroke-blue-500 transition-transform hover:scale-125 dark:fill-[#121620] dark:stroke-blue-400"
                          strokeWidth={1.75}
                        />
                        <title>Drag to another ticket to add dependency</title>
                      </g>
                    )}
                  </g>
                );
              })}
            </g>
          </svg>
        )}
      </div>
    </div>
  );
};
