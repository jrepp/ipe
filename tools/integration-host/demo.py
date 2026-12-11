#!/usr/bin/env python3
"""Install agent-authored JS in the endpoint and capture its run/evidence APIs."""
import argparse
import html
import webbrowser
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
REPOSITORIES = ['jrepp/ipe', 'actions/checkout', 'actions/setup-python', 'actions/setup-node', 'actions/upload-artifact', 'actions/upload-pages-artifact', 'actions/configure-pages', 'actions/deploy-pages']

def render_snapshot(snapshot):
    """Bundle the monitor and trace assets without starting a host or provider."""
    page_html = (ROOT/'tools/integration-host/index.html').read_text()
    embedded = json.dumps(snapshot).replace('&','\\u0026').replace('<','\\u003c').replace('>','\\u003e')
    page_html = page_html.replace('<script id="monitor-app">', '<script id="host-snapshot" type="application/json">'+embedded+'</script><script id="monitor-app">', 1)
    # Keep shared snapshots self-contained and independent of a CDN or host.
    for asset in ['d3.v7.9.0.min.js', 'trace-model.js', 'trace-view.js', 'governance-view.js']:
        relative = 'vendor/'+asset if asset.startswith('d3.') else asset
        source = (ROOT/'tools/integration-host'/relative).read_text().replace('</script', '<\\/script')
        page_html = page_html.replace('<script src="assets/'+asset+'"></script>', '<script>'+source+'</script>')
    tokens_style = (ROOT/'design/tokens.css').read_text()
    page_html = page_html.replace('<link rel="stylesheet" href="assets/tokens.css">', '<style>'+tokens_style+'</style>')
    style = (ROOT/'tools/integration-host/trace-view.css').read_text()
    page_html = page_html.replace('<link rel="stylesheet" href="assets/trace-view.css">', '<style>'+style+'</style>')
    style = (ROOT/'tools/integration-host/governance-view.css').read_text()
    page_html = page_html.replace('<link rel="stylesheet" href="assets/governance-view.css">', '<style>'+style+'</style>')
    return page_html

def configuration(output, port):
    connection = {'id': 'github', 'origin': 'https://api.github.com/', 'headers': {'x-github-api-version': '2022-11-28'}}
    connection['git_credential_url'] = 'https://github.com'
    repo = {'kind': 'path', 'values': REPOSITORIES}
    root = {'kind': 'path', 'values': ['jrepp/ipe']}
    def op(name, path, parameters, decoder='json', fields=None, **kwargs):
        return dict(name=name, connection='github', path=path, parameters=parameters, decoder=decoder, fields=fields or [], **kwargs)
    operations = [
        op('resolve_revision', '/repos/{repository}/commits/{revision}', {'repository': repo, 'revision': {'kind': 'ref'}}, fields=['sha']),
        op('read_definition', '/repos/{repository}/contents/{path}', {'repository': repo, 'revision': {'kind': 'sha'}, 'path': {'kind': 'path'}}, decoder='yaml', snapshot_source={'namespace':'github','resource_parameter':'repository','path_parameter':'path','revision_parameter':'revision'}, accept='application/vnd.github.raw+json', query={'ref': '{revision}'}),
        op('read_source', '/repos/{repository}/contents/{path}', {'repository': repo, 'revision': {'kind': 'sha'}, 'path': {'kind': 'path'}}, decoder='text', accept='application/vnd.github.raw+json', query={'ref': '{revision}'}),
        op('list_tree', '/repos/{repository}/git/trees/{revision}', {'repository': repo, 'revision': {'kind': 'sha'}}, fields=['path', 'type'], pointer='/tree', max_records=128, query={'recursive': '1'}),
        op('list_runs', '/repos/{repository}/actions/workflows/{workflow}/runs', {'repository': root, 'revision': {'kind': 'sha'}, 'workflow': {'kind': 'identifier', 'values': ['docs-site.yml']}}, fields=['id', 'head_sha', 'name', 'event', 'path', 'status', 'conclusion', 'run_attempt', 'created_at', 'run_started_at', 'updated_at', 'html_url'], pointer='/workflow_runs', max_records=3, query={'head_sha': '{revision}', 'per_page': '3'}),
        op('list_jobs', '/repos/{repository}/actions/runs/{run_id}/attempts/{attempt}/jobs', {'repository': root, 'run_id': {'kind': 'integer'}, 'attempt': {'kind': 'integer'}}, fields=['id', 'name', 'status', 'conclusion', 'started_at', 'completed_at', 'steps', 'head_sha'], pointer='/jobs', max_records=6, query={'per_page': '6'}),
        op('list_environments', '/repos/{repository}/environments', {'repository': root}, fields=['id', 'name', 'protection_rules', 'deployment_branch_policy'], pointer='/environments', max_records=8, query={'per_page': '20', 'page': '1'}),
        op('list_rulesets', '/repos/{repository}/rulesets', {'repository': root}, fields=['id', 'name', 'target', 'source_type', 'source', 'enforcement'], max_records=6, query={'per_page': '20', 'page': '1', 'includes_parents': 'true'}),
        op('get_ruleset', '/repos/{repository}/rulesets/{ruleset_id}', {'repository': root, 'ruleset_id': {'kind': 'integer'}}, fields=['id', 'name', 'target', 'source_type', 'source', 'enforcement', 'conditions', 'rules', 'bypass_actors']),
    ]
    return {'listen': f'127.0.0.1:{port}', 'api_token_env': 'IPE_HOST_OPERATOR_TOKEN', 'state_dir': str(output / 'state'), 'connections': [connection], 'operations': operations}

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, default=ROOT / 'target/integration-host-demo')
    parser.add_argument('--port', type=int, default=8767)
    parser.add_argument('--serve', action='store_true')
    parser.add_argument('--open', action='store_true', help='Open the live monitor through a private local launcher')
    parser.add_argument('--prove-schedule', action='store_true')
    parser.add_argument('--prove-review', action='store_true', help='Prove accept and restore against two live captures')
    args = parser.parse_args()
    output = args.out.resolve()
    output.mkdir(parents=True, exist_ok=True)
    token = secrets.token_urlsafe(40)
    config = configuration(output, args.port)
    config_path = output / 'host-config.json'
    config_path.write_text(json.dumps(config, indent=2)+'\n')
    env_path = output / 'operator.env'
    fd = os.open(env_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, 'w') as f:
        f.write('export IPE_HOST_OPERATOR_TOKEN='+token+'\n')
    env = dict(os.environ, IPE_HOST_OPERATOR_TOKEN=token)
    process = subprocess.Popen([str(ROOT/'target/debug/ipe-integration'), str(config_path), '--host'], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    base = f'http://127.0.0.1:{args.port}'
    launcher = output / 'open-monitor.html'
    fd = os.open(launcher, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, 'O_NOFOLLOW', 0), 0o600)
    os.fchmod(fd, 0o600)
    with os.fdopen(fd, 'w') as f:
        f.write('<!doctype html><meta name="referrer" content="no-referrer"><title>Open IPE monitor</title>'
                '<form method="post" action="'+base+'/session"><input type="hidden" name="token" value="'+html.escape(token, quote=True)+'">'
                '<button>Open integration monitor</button></form><script>document.querySelector("form").submit()</script>')
    def api(path, method='GET', data=None):
        request = urllib.request.Request(base+path, method=method, data=None if data is None else json.dumps(data).encode(), headers={'Authorization': 'Bearer '+token, 'Content-Type': 'application/json'})
        with urllib.request.urlopen(request, timeout=15) as response:
            return json.load(response)
    package = {'source': (ROOT/'testing/integration/hosted/github-actions.js').read_text(), 'operations': [o['name'] for o in config['operations']], 'input': {'repository': 'jrepp/ipe', 'revision': '8346e53d0b428b701349817df6624f0ad33a1639', 'workflow': '.github/workflows/docs-site.yml', 'allowed_repositories': REPOSITORIES}, 'interval_seconds': 2 if args.prove_schedule else 300, 'enabled': True, 'fact_ttl_seconds': 900, 'output_kinds': ['definition', 'evidence', 'constraint', 'invocation', 'fact', 'outcome', 'association', 'governance']}
    try:
        for _ in range(100):
            if process.poll() is not None:
                raise RuntimeError('Host failed to start: '+process.stderr.read().decode()[:100])
            try:
                api('/v1/host/capabilities')
                break
            except (OSError, urllib.error.URLError):
                time.sleep(0.1)
        else:
            raise RuntimeError('Host readiness timed out')
        installation = api('/v1/integrations/github_actions', 'PUT', package)
        run = api('/v1/integrations/github_actions/runs', 'POST')['run_id']
        history = None
        for _ in range(400):
            history = api('/v1/integrations/github_actions/runs')
            manual = next((r for r in history['runs'] if r['id'] == run), None)
            if manual and manual['status'] == 'failed':
                raise RuntimeError('Hosted extraction failed: '+str(manual['error']))
            success = manual and manual['status'] == 'succeeded'
            scheduled = any(r['trigger']=='schedule' and r['status']=='succeeded' for r in history['runs'])
            if success and (not args.prove_schedule or scheduled):
                break
            time.sleep(0.5)
        else:
            raise RuntimeError('Hosted run timed out')
        review_proof = None
        if args.prove_review:
            first = api('/v1/integrations/github_actions/revisions')['candidate']
            api('/v1/integrations/github_actions/revisions/'+first+'/accept', 'POST')
            package = dict(package, enabled=False, source=package['source']+'\n// Review proof: same mapping, new authored revision.\n')
            api('/v1/integrations/github_actions', 'PUT', package)
            next_run = api('/v1/integrations/github_actions/runs', 'POST')['run_id']
            for _ in range(400):
                history = api('/v1/integrations/github_actions/runs')
                latest = next(r for r in history['runs'] if r['id'] == next_run)
                if latest['status'] != 'running':
                    break
                time.sleep(0.5)
            assert latest['status'] == 'succeeded', 'Review capture failed'
            revisions = api('/v1/integrations/github_actions/revisions')
            second = revisions['candidate']
            assert first != second, 'Changed collector source must create a revision'
            api('/v1/integrations/github_actions/revisions/'+second+'/accept', 'POST')
            before = api('/v1/integrations/github_actions/records')['records']
            api('/v1/integrations/github_actions/revisions/'+first+'/restore', 'POST')
            catalog = api('/v1/integrations/github_actions/catalog')
            after = api('/v1/integrations/github_actions/records')['records']
            assert before == after, 'Restore must preserve observed records and expiry'
            assert catalog['accepted'] == first, 'Restore must select the prior catalog'
            explanations = api('/v1/integrations/github_actions/explanations')
            assert len(explanations['operations']) == 2
            assert all(o['status'] == 'unknown' for o in explanations['operations'])
            review_proof = {'accepted_first':first, 'accepted_second':second, 'restored':catalog['accepted'],
                'records_unchanged_by_restore':True, 'operations':len(explanations['operations']),
                'diff_categories':sorted({c['category'] for c in revisions['diff']['changes']}),
                'context_changed':revisions['collection_context_changed'],
                'limitation':'The second live capture changes collector source. Requirement and external source changes use deterministic tests.'}
        snapshot = {'review_proof': review_proof, 'installation': installation, 'program': api('/v1/integrations/github_actions'), 'list': api('/v1/integrations'), 'history': history, 'records': api('/v1/integrations/github_actions/records'), 'coverage': api('/v1/integrations/github_actions/coverage'), 'explanations': api('/v1/integrations/github_actions/explanations'), 'operations': api('/v2/integrations/github_actions/operations'), 'revisions': api('/v1/integrations/github_actions/revisions')}
        # Preserve the native relationships for each retained capture in offline review.
        snapshot['coverage_explanations'] = {
            str(capture['id']): api('/v2/integrations/github_actions/runs/'+str(capture['id'])+'/coverage-explanation')
            for capture in history['runs']
        }
        encoded = json.dumps(snapshot, indent=2)
        if token in encoded:
            raise RuntimeError('Credential disclosure detected')
        (output/'snapshot.json').write_text(encoded+'\n')
        (output/'snapshot.html').write_text(render_snapshot(snapshot))
        counts = {kind:sum(r['record']['kind']==kind and bool(r['record'].get('model')) for r in snapshot['records']['records']) for kind in ['definition','evidence','constraint','invocation','fact']}
        counts['legacy_untyped_records'] = sum(not bool(r['record'].get('model')) for r in snapshot['records']['records'])
        counts['external_outcomes'] = len(history['external_outcomes'])
        counts['successful_runs'] = sum(r['status']=='succeeded' for r in history['runs'])
        print(json.dumps({'endpoint':base, 'counts':counts, 'snapshot':str(output/'snapshot.html'), 'operator_environment':str(env_path), 'monitor_launcher':str(launcher)}, indent=2), flush=True)
        if args.serve:
            if args.open:
                webbrowser.open(launcher.as_uri())
            print('Host remains active. Open open-monitor.html to connect without copying a token. Ctrl-C stops it.', flush=True)
            process.wait()
    except KeyboardInterrupt:
        pass
    finally:
        if process.poll() is None:
            process.send_signal(signal.SIGTERM)
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        process.stderr.close()

if __name__ == '__main__':
    main()
