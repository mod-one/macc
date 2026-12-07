import React, { useEffect, useState } from 'react';
import { Navigate } from 'react-router-dom';
import { getStatus } from '../api/client';
import type { ApiCoordinatorStatus } from '../api/models';
import { coordinatorIsRunning } from '../coordinatorState';

/** Landing route: live view while a coordinator or supervisor is at work. */
export function startPath(status: ApiCoordinatorStatus | null): string {
  return status && (coordinatorIsRunning(status) || status.supervisor_running) ? '/ops/live' : '/welcome';
}

const Start: React.FC = () => {
  const [target, setTarget] = useState<string | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    // Never hold the landing page on a slow or unavailable server.
    const fallback = window.setTimeout(() => setTarget((t) => t ?? '/welcome'), 3000);
    getStatus({ signal: controller.signal })
      .then((status) => setTarget((t) => t ?? startPath(status)))
      .catch(() => setTarget((t) => t ?? '/welcome'));
    return () => {
      window.clearTimeout(fallback);
      controller.abort();
    };
  }, []);

  return target ? <Navigate to={target} replace /> : null;
};

export default Start;
