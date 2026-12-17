// Browser shim for Node `os` (reference Next.js client bundle has no real `os`).
const ua = typeof navigator !== "undefined" ? navigator.userAgent || "" : "";
export function platform() {
  if (/Windows/i.test(ua)) return "win32";
  if (/Mac OS X|Macintosh/i.test(ua)) return "darwin";
  return "linux";
}
export function arch() {
  return /arm64|aarch64/i.test(ua) ? "arm64" : "x64";
}
export function homedir() { return ""; }
export function tmpdir() { return ""; }
export function hostname() { return ""; }
export const EOL = "\n";
export default { platform, arch, homedir, tmpdir, hostname, EOL };
