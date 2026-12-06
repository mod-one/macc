import { create } from 'zustand';
import { coordinatorActionUnavailable } from './coordinatorState';
import { requestCoordinatorLaunch } from './stores/coordinatorLaunchStore';
import { getStatus, postCoordinatorAction, launchCoordinator } from './api/client';
import type {
  ApiCoordinatorAction,
  ApiCoordinatorCommandResult,
  ApiCoordinatorStatus,
} from './api/models';

interface CoordinatorStoreState {
  status: ApiCoordinatorStatus | null;
  loadError: string | null;
  isLoadingStatus: boolean;
  pendingAction: ApiCoordinatorAction | null;
}

interface CoordinatorStoreActions {
  loadStatus: (signal?: AbortSignal) => Promise<ApiCoordinatorStatus | null>;
  runAction: (action: ApiCoordinatorAction) => Promise<ApiCoordinatorCommandResult>;
}

type CoordinatorStore = CoordinatorStoreState & CoordinatorStoreActions;

const initialState: CoordinatorStoreState = {
  status: null,
  loadError: null,
  isLoadingStatus: true,
  pendingAction: null,
};

export const useCoordinatorStore = create<CoordinatorStore>((set, get) => {
  let requestId = 0;
  let appliedId = 0;
  return {
    ...initialState,
    async loadStatus(signal) {
      const id = ++requestId;
      set({ isLoadingStatus: true });

      try {
        const status = await getStatus({ signal });
        if (id > appliedId && !signal?.aborted) {
          appliedId = id;
          set({ status, loadError: null });
        }
        return status;
      } catch (error) {
        if (error instanceof DOMException && error.name === 'AbortError') return null;
        if (id > appliedId) {
          appliedId = id;
          const message = error instanceof Error ? error.message : 'Unexpected coordinator error.';
          set({ loadError: message });
        }
        throw error;
      } finally {
        if (id === requestId) set({ isLoadingStatus: false });
      }
    },
    async runAction(action) {
      const { status, pendingAction } = get();
      if (pendingAction) throw new Error('A coordinator action is already in progress.');
      const unavailable = status && coordinatorActionUnavailable(action, status);
      if (unavailable) throw new Error(unavailable);
      set({ pendingAction: action });

      try {
        const result = action === 'run'
          ? await launchCoordinator(await requestCoordinatorLaunch())
          : await postCoordinatorAction(action);

        if (result.status) {
          appliedId = requestId;
          set({ status: result.status, loadError: null });
        } else {
          // A refresh failure does not invalidate the accepted action.
          await get().loadStatus().catch(() => undefined);
        }
        return result;
      } catch (error) {
        if (!(error instanceof DOMException && error.name === 'AbortError')) {
          await get().loadStatus().catch(() => undefined);
        }
        throw error;
      } finally {
        set({ pendingAction: null });
      }
    },
  };
});
