"""Prevent a successful merge gate from concealing missing or failed CI."""
import json
import os
from pathlib import Path
import subprocess
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / '.github/workflows'
GATES = ['ci.yml', 'security.yml', 'coverage.yml', 'bench.yml']
# Coverage and benchmarks are nightly measurements; every job in those
# workflows runs on each event, so their gates stay strict.
STRICT_GATES = ['coverage.yml', 'bench.yml']


def load(path):
    # BaseLoader preserves the GitHub Actions `on` key as text (YAML 1.2).
    return yaml.load(path.read_text(), Loader=yaml.BaseLoader)


def gate_of(workflow):
    jobs = load(WORKFLOWS / workflow)['jobs']
    gate = jobs['queue-gate']
    assert set(gate['needs']) == set(jobs) - {'queue-gate'}, workflow
    assert gate['if'] == '${{ !cancelled() }}', workflow
    assert gate['steps'][0]['env']['JOB_RESULTS'] == '${{ toJSON(needs) }}', workflow
    return gate


def run_gate_step(gate, results, event=None):
    step = gate['steps'][0]
    env = dict(os.environ,
               JOB_RESULTS=results if isinstance(results, str) else json.dumps(results))
    if event is not None:
        env['EVENT_NAME'] = event
    return subprocess.run(['bash', '-e', '-c', step['run']],
                          env=env, capture_output=True, timeout=5)


class MergeQueueChecks(unittest.TestCase):
    def test_strict_gates_reject_any_non_success(self):
        for name in STRICT_GATES:
            gate = gate_of(name)
            with self.subTest(workflow=name):
                for state in ['success', 'failure', 'cancelled', 'skipped', 'unknown', None]:
                    results = {job: {'result': 'success'} for job in gate['needs']}
                    results[gate['needs'][0]]['result'] = state
                    run = run_gate_step(gate, results)
                    self.assertEqual(run.returncode == 0, state == 'success', (name, state))
                for bad in ['{}', 'not-json']:
                    run = run_gate_step(gate, bad)
                    self.assertNotEqual(run.returncode, 0)

    def test_tiered_gates_track_event_and_reject_failures(self):
        # ci.yml: `test` (full matrix) runs nightly; `test-pr` runs on PRs
        # and pushes. The gate must require the leg that matches the event.
        ci_gate = gate_of('ci.yml')
        self.assertEqual(ci_gate['steps'][0]['env']['EVENT_NAME'],
                         '${{ github.event_name }}')
        baseline = {job: {'result': 'success'} for job in ci_gate['needs']}
        for event in ['pull_request', 'push']:
            self.assertEqual(run_gate_step(ci_gate, baseline, event).returncode, 0)
            nightly_skipped = dict(baseline, test={'result': 'skipped'})
            self.assertEqual(run_gate_step(ci_gate, nightly_skipped, event).returncode, 0)
            pr_leg_skipped = dict(baseline, **{'test-pr': {'result': 'skipped'}})
            self.assertNotEqual(run_gate_step(ci_gate, pr_leg_skipped, event).returncode, 0)
        # Manual dispatch runs the nightly tier and is gated like schedule.
        for event in ['schedule', 'workflow_dispatch']:
            self.assertEqual(run_gate_step(ci_gate, baseline, event).returncode, 0)
            matrix_skipped = dict(baseline, test={'result': 'skipped'})
            self.assertNotEqual(run_gate_step(ci_gate, matrix_skipped, event).returncode, 0)
            # The PR leg is skipped on nightly/dispatch events and stays optional.
            pr_leg_skipped = dict(baseline, **{'test-pr': {'result': 'skipped'}})
            self.assertEqual(run_gate_step(ci_gate, pr_leg_skipped, event).returncode, 0)
        for job in ci_gate['needs']:
            for event in ['pull_request', 'schedule', 'workflow_dispatch']:
                failed = dict(baseline, **{job: {'result': 'failure'}})
                run = run_gate_step(ci_gate, failed, event)
                self.assertNotEqual(run.returncode, 0, (job, event))
        for state in ['cancelled', 'unknown', None]:
            results = dict(baseline, clippy={'result': state})
            self.assertNotEqual(run_gate_step(ci_gate, results, 'pull_request').returncode, 0)
        for bad in ['{}', 'not-json']:
            self.assertNotEqual(run_gate_step(ci_gate, bad, 'pull_request').returncode, 0)

        # security.yml: audit, deny, and Miri run on every event; sanitizers
        # and supply-chain run nightly.
        sec_gate = gate_of('security.yml')
        self.assertEqual(sec_gate['steps'][0]['env']['EVENT_NAME'],
                         '${{ github.event_name }}')
        sec_baseline = {job: {'result': 'success'} for job in sec_gate['needs']}
        for event in ['pull_request', 'push']:
            self.assertEqual(run_gate_step(sec_gate, sec_baseline, event).returncode, 0)
            nightly_skipped = dict(sec_baseline, sanitizers={'result': 'skipped'},
                                   **{'supply-chain': {'result': 'skipped'}})
            self.assertEqual(run_gate_step(sec_gate, nightly_skipped, event).returncode, 0)
        for event in ['schedule', 'workflow_dispatch']:
            self.assertEqual(run_gate_step(sec_gate, sec_baseline, event).returncode, 0)
            for nightly_job in ['sanitizers', 'supply-chain']:
                skipped = dict(sec_baseline, **{nightly_job: {'result': 'skipped'}})
                self.assertNotEqual(run_gate_step(sec_gate, skipped, event).returncode, 0)
        for job in ['cargo-audit', 'cargo-deny', 'miri']:
            for event in ['pull_request', 'schedule', 'workflow_dispatch']:
                failed = dict(sec_baseline, **{job: {'result': 'failure'}})
                run = run_gate_step(sec_gate, failed, event)
                self.assertNotEqual(run.returncode, 0, (job, event))
        for bad in ['{}', 'not-json']:
            self.assertNotEqual(run_gate_step(sec_gate, bad, 'pull_request').returncode, 0)

    def test_nightly_tiering_moves_measurement_and_deep_checks_off_prs(self):
        for name in ['bench.yml', 'coverage.yml']:
            workflow = load(WORKFLOWS / name)
            with self.subTest(workflow=name):
                self.assertNotIn('pull_request', workflow['on'])
                self.assertNotIn('push', workflow['on'])
                self.assertIn('schedule', workflow['on'])
                self.assertIn('workflow_dispatch', workflow['on'])
        ci = load(WORKFLOWS / 'ci.yml')
        self.assertIn('schedule', ci['on'])
        self.assertIn('workflow_dispatch', ci['on'])
        self.assertEqual(ci['jobs']['test']['if'],
                         "github.event_name == 'schedule' || github.event_name == 'workflow_dispatch'")
        self.assertEqual(ci['jobs']['test-pr']['if'],
                         "github.event_name != 'schedule' && github.event_name != 'workflow_dispatch'")
        self.assertIn('test-pr', ci['jobs']['queue-gate']['needs'])
        test_pr_commands = [step.get('run', '') for step in ci['jobs']['test-pr']['steps']]
        self.assertIn('cargo test --locked --workspace --all-features --verbose',
                      test_pr_commands)
        security = load(WORKFLOWS / 'security.yml')
        self.assertIn('workflow_dispatch', security['on'])
        for job in ['sanitizers', 'supply-chain']:
            self.assertEqual(security['jobs'][job]['if'],
                             "github.event_name == 'schedule' || github.event_name == 'workflow_dispatch'")
        for job in ['cargo-audit', 'cargo-deny', 'miri']:
            self.assertIsNone(security['jobs'][job].get('if'))
        # The merge queue must not require checks that only run nightly.
        config = load(ROOT / '.mergify.yml')
        queue = config['queue_rules'][0]
        conditions = ' '.join(queue['queue_conditions'] + queue['merge_conditions'])
        self.assertNotIn('Coverage gate', conditions)
        self.assertNotIn('Performance gate', conditions)

    def test_required_checks_exist_and_run_on_all_pr_changes(self):
        config = load(ROOT / '.mergify.yml')
        queue = config['queue_rules'][0]
        prefix = 'check-success=@github-actions/'
        entry = {c[len(prefix):] for c in queue['queue_conditions'] if c.startswith(prefix)}
        merge = {c[len(prefix):] for c in queue['merge_conditions'] if c.startswith(prefix)}
        self.assertTrue(merge)
        self.assertEqual(entry, merge)
        self.assertIn('Workflow validation', merge)
        definitions = {}
        for path in WORKFLOWS.glob('*.yml'):
            workflow = load(path)
            for job in workflow.get('jobs', {}).values():
                name = job.get('name')
                if name in merge:
                    self.assertNotIn(name, definitions, f'Duplicate required check: {name}')
                    definitions[name] = path
                    self.assertIn('pull_request', workflow['on'])
                    trigger = workflow['on']['pull_request'] or {}
                    self.assertNotIn('paths', trigger)
                    self.assertNotIn('paths-ignore', trigger)
                    self.assertNotIn('types', trigger)
                    if 'branches' in trigger:
                        self.assertIn('main', trigger['branches'])
                    self.assertNotIn('branches-ignore', trigger)
                    self.assertIn(job.get('if'), [None, '${{ !cancelled() }}'])
        self.assertEqual(merge, set(definitions))

    def test_release_builds_are_partitioned_without_removing_pr_tests(self):
        ci = load(WORKFLOWS / 'ci.yml')
        matrix = ci['jobs']['build-release']['strategy']['matrix']['include']
        self.assertEqual({entry['target'] for entry in matrix}, {'x86_64-unknown-linux-gnu'})
        test_matrix = ci['jobs']['test']['strategy']['matrix']
        self.assertEqual(set(test_matrix['os']), {'ubuntu-latest', 'macos-latest', 'windows-latest'})
        self.assertEqual(ci['jobs']['test']['strategy']['fail-fast'], 'false')
        test_commands = [step.get('run', '') for step in ci['jobs']['test']['steps']]
        self.assertIn('cargo test --locked --workspace --all-features --verbose', test_commands)
        self.assertFalse(any(command.startswith('cargo build ') for command in test_commands))
        runtime = load(WORKFLOWS / 'runtime-data.yml')['jobs']['acceptance']['steps']
        runtime_commands = [step.get('run', '') for step in runtime]
        self.assertFalse(any(command.startswith('cargo test ') for command in runtime_commands))
        self.assertIn('make policy-acceptance', runtime_commands)
        self.assertIn('python3 scripts/accept-runtime-data.py', runtime_commands)
        self.assertIn('build-release', ci['jobs']['queue-gate']['needs'])
        self.assertIn('test', ci['jobs']['queue-gate']['needs'])
        nightly = load(WORKFLOWS / 'nightly-release-build.yml')
        self.assertIn('schedule', nightly['on'])
        self.assertIn('workflow_dispatch', nightly['on'])
        self.assertNotIn('pull_request', nightly['on'])
        job = nightly['jobs']['build']
        self.assertEqual(job['strategy']['fail-fast'], 'false')
        targets = {entry['target'] for entry in job['strategy']['matrix']['include']}
        self.assertEqual(targets, {'x86_64-apple-darwin', 'aarch64-apple-darwin', 'x86_64-pc-windows-msvc'})
        steps = job['steps']
        self.assertTrue(any('cargo build --locked --workspace --release' in step.get('run', '') for step in steps))
        self.assertTrue(any('scripts/check-release-artifact.py' in step.get('run', '') for step in steps))
        upload = next(step for step in steps if step.get('uses', '').startswith('actions/upload-artifact@'))
        self.assertEqual(upload['with']['if-no-files-found'], 'error')

    def test_review_and_hold_conditions_have_no_auto_approval(self):
        config = load(ROOT / '.mergify.yml')
        queue = config['queue_rules'][0]
        for key in ['queue_conditions', 'merge_conditions']:
            self.assertIn('#approved-reviews-by>=1', queue[key])
            self.assertIn('#changes-requested-reviews-by=0', queue[key])
        for condition in ['base=main', '-draft', 'label!=do-not-merge', 'label!=work-in-progress']:
            self.assertIn(condition, queue['queue_conditions'])
        for rule in config.get('pull_request_rules', []):
            self.assertNotIn('review', rule.get('actions', {}))
        self.assertGreater(int(config['merge_queue']['max_parallel_checks']), 1)


if __name__ == '__main__':
    unittest.main()