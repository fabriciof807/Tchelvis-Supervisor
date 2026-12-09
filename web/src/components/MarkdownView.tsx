import React from 'react';
import { CheckCircle2, Circle } from 'lucide-react';

interface MarkdownViewProps {
  content: string;
  compact?: boolean;
}

function renderInline(text: string): React.ReactNode[] {
  const tokens: React.ReactNode[] = [];
  const regex = /(`[^`]+`|\*\*[^*]+\*\*|\*[^*]+\*)/g;
  let lastIndex = 0;
  let match: RegExpExecArray | null;
  let keyIdx = 0;

  while ((match = regex.exec(text)) !== null) {
    if (match.index > lastIndex) {
      tokens.push(text.slice(lastIndex, match.index));
    }
    const raw = match[0];
    if (raw.startsWith('`') && raw.endsWith('`')) {
      tokens.push(
        <code
          key={keyIdx++}
          className="rounded bg-zinc-100 px-1.5 py-0.5 font-mono text-[12px] text-zinc-800 dark:bg-white/[0.06] dark:text-zinc-200"
        >
          {raw.slice(1, -1)}
        </code>,
      );
    } else if (raw.startsWith('**') && raw.endsWith('**')) {
      tokens.push(
        <strong key={keyIdx++} className="font-semibold text-zinc-950 dark:text-zinc-50">
          {raw.slice(2, -2)}
        </strong>,
      );
    } else if (raw.startsWith('*') && raw.endsWith('*')) {
      tokens.push(
        <em key={keyIdx++} className="italic text-zinc-600 dark:text-zinc-300">
          {raw.slice(1, -1)}
        </em>,
      );
    }
    lastIndex = match.index + raw.length;
  }

  if (lastIndex < text.length) {
    tokens.push(text.slice(lastIndex));
  }
  return tokens;
}

export const MarkdownView: React.FC<MarkdownViewProps> = ({ content, compact = false }) => {
  const lines = content.split('\n');
  const elements: React.ReactNode[] = [];
  let inCode = false;
  let codeLines: string[] = [];

  const flushCode = (idx: number) => {
    elements.push(
      <pre
        key={`code-${idx}`}
        className="my-2.5 overflow-x-auto rounded-lg border border-zinc-200 bg-zinc-50 px-3.5 py-2.5 font-mono text-[12px] leading-relaxed text-zinc-800 dark:border-zinc-800 dark:bg-[#0B0E14] dark:text-zinc-200"
      >
        {codeLines.join('\n')}
      </pre>,
    );
    codeLines = [];
  };

  lines.forEach((line, idx) => {
    const trimmed = line.trim();
    if (trimmed.startsWith('```')) {
      if (inCode) {
        flushCode(idx);
        inCode = false;
      } else {
        inCode = true;
      }
      return;
    }
    if (inCode) {
      codeLines.push(line);
      return;
    }

    if (!trimmed) {
      elements.push(<div key={`sp-${idx}`} className={compact ? 'h-1.5' : 'h-2.5'} />);
      return;
    }

    if (trimmed.startsWith('### ')) {
      elements.push(
        <h4
          key={`h3-${idx}`}
          className="mt-4 mb-1.5 font-display text-[13.5px] font-semibold tracking-tight text-zinc-900 dark:text-zinc-100"
        >
          {renderInline(trimmed.slice(4))}
        </h4>,
      );
      return;
    }

    if (trimmed.startsWith('## ')) {
      elements.push(
        <h3
          key={`h2-${idx}`}
          className="mt-5 mb-2 border-b border-zinc-200/80 pb-1.5 font-display text-[15px] font-semibold tracking-tight text-zinc-950 dark:border-zinc-800/80 dark:text-zinc-50"
        >
          {renderInline(trimmed.slice(3))}
        </h3>,
      );
      return;
    }

    if (trimmed.startsWith('# ')) {
      elements.push(
        <h2
          key={`h1-${idx}`}
          className="mt-4 mb-2 font-display text-[17px] font-semibold tracking-tight text-zinc-950 dark:text-zinc-50"
        >
          {renderInline(trimmed.slice(2))}
        </h2>,
      );
      return;
    }

    if (trimmed.startsWith('- [x] ') || trimmed.startsWith('- [X] ')) {
      elements.push(
        <div key={`chk-${idx}`} className="flex items-start gap-2 py-0.5">
          <CheckCircle2 className="mt-0.5 h-3.5 w-3.5 shrink-0 text-emerald-600 dark:text-emerald-400" />
          <span className="text-zinc-700 dark:text-zinc-300">{renderInline(trimmed.slice(6))}</span>
        </div>,
      );
      return;
    }

    if (trimmed.startsWith('- [ ] ')) {
      elements.push(
        <div key={`chk-${idx}`} className="flex items-start gap-2 py-0.5">
          <Circle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-zinc-400 dark:text-zinc-500" />
          <span className="text-zinc-700 dark:text-zinc-300">{renderInline(trimmed.slice(6))}</span>
        </div>,
      );
      return;
    }

    if (trimmed.startsWith('- ') || trimmed.startsWith('* ')) {
      elements.push(
        <div key={`li-${idx}`} className="flex items-start gap-2 py-0.5 pl-1">
          <span className="mt-2 h-1 w-1 shrink-0 rounded-full bg-zinc-400 dark:bg-zinc-500" />
          <span className="min-w-0 flex-1 text-zinc-700 dark:text-zinc-300">
            {renderInline(trimmed.slice(2))}
          </span>
        </div>,
      );
      return;
    }

    const numMatch = trimmed.match(/^(\d+)\.\s+(.*)$/);
    if (numMatch) {
      elements.push(
        <div key={`ol-${idx}`} className="flex items-start gap-2 py-0.5 pl-0.5">
          <span className="min-w-[1.25rem] font-mono text-xs text-zinc-500 dark:text-zinc-400">
            {numMatch[1]}.
          </span>
          <span className="min-w-0 flex-1 text-zinc-700 dark:text-zinc-300">
            {renderInline(numMatch[2])}
          </span>
        </div>,
      );
      return;
    }

    elements.push(
      <p
        key={`p-${idx}`}
        className="whitespace-pre-wrap break-words leading-relaxed text-zinc-700 dark:text-zinc-300"
      >
        {renderInline(line)}
      </p>,
    );
  });

  if (inCode && codeLines.length > 0) {
    flushCode(lines.length);
  }

  return <div className={compact ? 'space-y-1 text-[13.5px]' : 'space-y-1 text-[14px]'}>{elements}</div>;
};
