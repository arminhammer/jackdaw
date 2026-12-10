/** `4s`, `3m 20s`, `2h 5m`, `3d 4h`. */
export function span(milliseconds: number): string {
	if (milliseconds < 1000) return `${Math.max(0, Math.round(milliseconds))}ms`;
	const seconds = Math.floor(milliseconds / 1000);
	if (seconds < 60) return `${seconds}s`;
	if (seconds < 3600) return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
	if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ${Math.floor((seconds % 3600) / 60)}m`;
	return `${Math.floor(seconds / 86400)}d ${Math.floor((seconds % 86400) / 3600)}h`;
}

export const since = (at: string | null, now: number) =>
	at ? `${span(now - Date.parse(at))} ago` : '—';

export const clockTime = (at: string | null) => (at ? new Date(at).toLocaleTimeString() : '');

export const dateTime = (at: string | null) => (at ? new Date(at).toLocaleString() : '—');

export const pretty = (value: unknown) => JSON.stringify(value ?? null, null, 2);

/** An error without the specification's URL that names its type: `runtime error: the card was declined`. */
export const plainError = (error: string) =>
	error.replace(/https:\/\/open-workflow-specification\.org\/spec\/[\d.]+\/errors\/([\w-]+):/g, '$1 error:');
