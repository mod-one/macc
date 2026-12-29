import { useEffect, useRef, useCallback } from 'react';
import { getWebClientId, heartbeatProjectOwnership } from '../api/client';
import { useEventSource } from './useEventSource';
import { useNotificationStore } from '../stores/notificationStore';
import { useOwnershipStore } from '../stores/ownershipStore';
import type { ApiEventPayload } from '../api/models';

const OWNERSHIP_EVENT_TYPES = new Set([
  'ownership_claimed',
  'ownership_released',
  'viewer_joined',
  'viewer_left',
  'takeover_requested',
  'takeover_accepted',
  'takeover_rejected',
  'owner_stale',
  'takeover_timeout',
  'ownership_heartbeat',
  'ownership_changed',
]);

export function useNotificationCenter() {
  const { events } = useEventSource('/events');
  const addNotification = useNotificationStore((state) => state.addNotification);
  const processed = useRef(new Set<string>());

  const processEvent = useCallback((payload: ApiEventPayload) => {
    const { type, status, msg, detail, task_id } = payload;

    if (payload.phase === 'ownership' || OWNERSHIP_EVENT_TYPES.has(type)) {
      if (type === 'takeover_requested') {
        const clientId = getWebClientId();
        const records = useOwnershipStore.getState().records;
        const isCurrentOwner = records.some((r) => r.owner?.client_id === clientId);
        if (isCurrentOwner) {
          void heartbeatProjectOwnership({ clientId }).catch(() => undefined);
        }
      }
      void useOwnershipStore.getState().fetchRecords();
      return;
    }

    // Task Failed / Blocked
    if (type === 'failed' || type === 'task_blocked' || type === 'command_error' || type === 'dispatch_failed') {
      addNotification({
        type: 'error',
        title: type === 'task_blocked' ? 'Task Blocked' : 'Action Failed',
        message: (msg as string) || (detail as string) || `Task ${task_id || 'unknown'} encountered an error.`,
      });
    } 
    // Task Merged / Completed
    else if (type === 'commit_created' || type === 'integrate_done') {
      addNotification({
        type: 'success',
        title: 'Task Merged',
        message: (msg as string) || (detail as string) || `Task ${task_id} was successfully merged.`,
      });
    }
    // Apply Completed
    else if (type === 'dispatch_complete') {
      addNotification({
        type: 'info',
        title: 'Apply Completed',
        message: (msg as string) || (detail as string) || 'Task dispatching complete.',
      });
    }
    // Coordinator Paused
    else if (status === 'paused' || type === 'quota_exhausted') {
      addNotification({
        type: 'warning',
        title: type === 'quota_exhausted' ? 'Quota Exhausted' : 'Coordinator Paused',
        message: (msg as string) || (detail as string) || 'The coordinator state has changed to paused.',
      });
    }
    // Doctor Issues (heuristically detect from event stream if possible)
    else if (payload.severity === 'error' || payload.severity === 'critical') {
      addNotification({
        type: 'error',
        title: 'Critical Issue',
        message: (msg as string) || (detail as string) || 'A critical system issue was detected.',
      });
    }
  }, [addNotification]);

  useEffect(() => {
    // The stream is newest first. Synthetic notifications may share the
    // last database cursor. Deduplicate identities within the bounded window.
    const visible = new Set<string>();
    for (const { payload } of [...events].reverse()) {
      if (!processed.current.has(payload.event_id) && !visible.has(payload.event_id)) {
        processEvent(payload);
      }
      visible.add(payload.event_id);
    }
    processed.current = visible;
  }, [events, processEvent]);
}
