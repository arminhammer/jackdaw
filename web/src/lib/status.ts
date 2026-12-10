import type { Status } from './api.ts';

/** Every state has a word and a mark, so that colour is never the only thing that tells them apart. */
export const STATUSES: { status: Status; label: string; mark: string; meaning: string }[] = [
	{ status: 'pending', label: 'Pending', mark: '◌', meaning: 'Waiting for a worker to pick it up' },
	{ status: 'running', label: 'Running', mark: '▶', meaning: 'Working, or waiting on something' },
	{ status: 'completed', label: 'Completed', mark: '✓', meaning: 'Finished with a result' },
	{ status: 'faulted', label: 'Failed', mark: '✕', meaning: 'Ended with an error' },
	{ status: 'cancelled', label: 'Cancelled', mark: '⊘', meaning: 'Stopped on request' }
];

export const statusInfo = (status: Status) => STATUSES.find((s) => s.status === status) ?? STATUSES[0];

export const isActive = (status: Status) => status === 'pending' || status === 'running';
