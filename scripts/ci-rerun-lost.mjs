// Runs the jobs of a workflow run again when all that went wrong is that GitHub had no machine for
// them. That happens to the macOS jobs on a busy day: after 15 minutes in the queue such a job ends
// without one step, which looks like a failure and says nothing about the change.
//
//   node scripts/ci-rerun-lost.mjs <owner/repository> <run id> <attempt>
import { execFileSync } from 'node:child_process';
import { pathToFileURL } from 'node:url';

const LOST = /^The job was not acquired by Runner of type hosted/;

/** The names of the jobs that never got a machine, or none if any job failed in another way. */
export function lost(jobs) {
  const bad = jobs.filter(({ conclusion }) => !['success', 'skipped', 'neutral'].includes(conclusion));
  const alike = bad.every(({ steps, messages }) => !steps.length && messages.some(message => LOST.test(message)));
  return alike ? bad.map(({ name }) => name) : [];
}

/** Whether a pull request has a newer one of `runs` than `run`. Only one of them may go on at a time,
 * so running the older one again would cancel the one that counts. */
export function replaced(run, runs) {
  return run.event === 'pull_request' && runs.some(other => other.event === run.event
    && other.run_number > run.run_number
    && other.workflow_id === run.workflow_id
    && other.head_branch === run.head_branch
    // A fork can have a branch of the same name.
    && other.head_repository?.id === run.head_repository?.id);
}

function main([repository, run, attempt]) {
  const api = (...args) => execFileSync('gh', ['api', ...args], { encoding: 'utf8' });
  const jobs = JSON.parse(api(`repos/${repository}/actions/runs/${run}/attempts/${attempt}/jobs?per_page=100`)).jobs;
  for (const job of jobs) {
    // Only a job without steps can be one of them, and few jobs are.
    job.messages = job.steps.length || job.conclusion === 'skipped' ? []
      : JSON.parse(api(`repos/${repository}/check-runs/${job.id}/annotations`)).map(({ message }) => message);
  }
  const names = lost(jobs);
  if (!names.length) return console.log('Nothing here failed for want of a machine alone.');
  // Asked last, since a push can come at any time.
  const old = JSON.parse(api(`repos/${repository}/actions/runs/${run}`));
  if (old.event === 'pull_request') {
    const query = new URLSearchParams({ event: old.event, branch: old.head_branch, per_page: '20' });
    const { workflow_runs: runs } = JSON.parse(api(`repos/${repository}/actions/workflows/${old.workflow_id}/runs?${query}`));
    if (replaced(old, runs)) return console.log(`Not running again, since ${old.head_branch} has a newer run: ${names.join(', ')}`);
  }
  api('-X', 'POST', `repos/${repository}/actions/runs/${run}/rerun-failed-jobs`);
  console.log(`Running again: ${names.join(', ')}`);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) main(process.argv.slice(2));
