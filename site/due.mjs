// What decides which pages go on the web: these ones, or the latest release's.
import { execFileSync } from 'node:child_process';

// Where the program is. A change to the site that came together with a change here describes something new.
const PROGRAM = ['app', 'crates', 'mobile', 'cloud', 'install.sh'];
// The commands page is made from these, so it changes when they do.
const COMMANDS = ['app/src/slash.rs', 'crates/teumi-view/src/slash.rs'];

export const git = (root, ...a) => execFileSync('git', a, { cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
export const has = (root, commit, inside = 'HEAD') => { try { git(root, 'merge-base', '--is-ancestor', commit, inside); return true; } catch { return false; } };
export const older = (a, b) => a.replace(/^v/, '').localeCompare(b.replace(/^v/, ''), 'en', { numeric: true }) < 0;

// Why the pages of this checkout have to wait for a release after `tag`. Nothing: they can go live now.
export function waits(root, tag, needs) {
  const release = `refs/tags/${tag}`;
  const why = older(tag, needs) ? [`the pages describe v${needs.replace(/^v/, '')}, and the latest release is ${tag}`] : [];
  // One line for each pull request, whether it was squashed or merged.
  for (const line of git(root, 'log', '--first-parent', '--format=%h %s', `${release}..HEAD`, '--', 'site').split('\n').filter(Boolean)) {
    if (git(root, 'diff', '--name-only', `${line.split(' ')[0]}^1`, line.split(' ')[0], '--', ...PROGRAM)) why.push(`it changed the site and the program: ${line}`);
  }
  if (git(root, 'diff', '--name-only', release, 'HEAD', '--', ...COMMANDS)) why.push(`the slash commands changed after ${tag}`);
  return why;
}
