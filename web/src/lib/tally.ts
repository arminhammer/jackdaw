import { workflowName, type Status, type Tally } from './api.ts';

/** How many runs the tallies say have `status`, of the workflow named `workflow` if one is. */
export const total = (tallies: Tally[], status: Status | null, workflow = '') =>
	tallies
		.filter(
			(tally) =>
				(!status || tally.status === status) &&
				(!workflow || workflowName(tally.workflow) === workflow)
		)
		.reduce((sum, tally) => sum + tally.count, 0);
