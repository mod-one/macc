import { elapsedLabel } from './elapsedLabel';

interface RuntimeAgesProps {
  start?: string | null;
  phase?: string | null;
  heartbeat?: string | null;
  now?: Date;
}

export function RuntimeAges({ start, phase, heartbeat, now = new Date() }: RuntimeAgesProps) {
  return (
    <span className="inline-flex flex-wrap gap-x-2 text-[11px] tabular-nums text-[var(--text-muted)]">
      <span>Age {elapsedLabel(start ?? null, now)}</span>
      <span>Phase age {elapsedLabel(phase ?? null, now)}</span>
      <span>HB {elapsedLabel(heartbeat ?? null, now)}</span>
    </span>
  );
}
