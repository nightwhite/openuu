#!/bin/bash
# Updates OpenUU on another Mac over SSH, with nothing to approve there: what scp or ssh brings
# over carries no quarantine mark.
#
#   update-over-ssh.sh OpenUU.zip [ssh options] user@host
#
# The options are those of the command OpenUU shows, e.g. -p 42001 -o HostKeyAlias=...
# The new build must be signed as the installed one is, or macOS would ask for screen recording and
# accessibility again. The swap runs there on its own, as stopping OpenUU also ends an SSH
# connection that goes through it, and the old build is put back if the new one does not do what
# the old one did. With a password instead of a key, ssh asks for it three times or more.
# The commands that run over there are put together here.
# shellcheck disable=SC2029
set -euo pipefail

if [[ $# -lt 2 || ! -f $1 ]]; then
  sed -n '2,11p' "$0" >&2
  exit 2
fi
zip=$1
shift
reach=(-o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)

# Run by bash there, whatever the login shell is, into a path with nothing in it to quote.
upload="/bin/bash -c 'f=\$(mktemp /tmp/openuu-update.XXXXXX) && cat >\"\$f\" && echo \"\$f\"'"
remote_zip=$(ssh "${reach[@]}" "$@" "$upload" <"$zip" | tail -n 1)
[[ $remote_zip =~ ^/tmp/openuu-update\.[A-Za-z0-9]+$ ]] || {
  echo "could not copy the build over" >&2
  exit 1
}

code=0
ssh "${reach[@]}" "$@" /bin/bash -s -- "$remote_zip" <<'REMOTE' || code=$?
set -euo pipefail

# One update of this Mac at a time: a second would remove what the first keeps to go back to.
# The lock is held by fd 9 of the processes of this update, so it goes with them however they end.
# The file stays: whoever removed it would lock another one.
acquire() {
  mkdir -p "$HOME/Library/Caches/openuu"
  exec 9>>"$HOME/Library/Caches/openuu/update.lock"
  perl -e 'use Fcntl ":flock"; open my $f, ">>&=", 9 or die; exit(flock($f, LOCK_EX | LOCK_NB) ? 0 : 1)' || {
    echo "another update of this Mac is running" >&2
    exit 1
  }
}

# Whatever can fail is done before OpenUU is touched.
prepare() {
  zip=$1
  staged=
  work=$(mktemp -d /tmp/openuu-update.XXXXXX)
  trap 'rm -rf "$work" "$zip" ${staged:+"$staged"}' EXIT
  ditto -x -k "$zip" "$work"
  new="$work/openuu.app"

  label=dev.openuu.hostd
  plist="$HOME/Library/LaunchAgents/$label.plist"
  app=/Applications/openuu.app
  if [[ -f $plist ]]; then
    program=$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments:0' "$plist")
    app=${program%/Contents/MacOS/*}
  fi
  previous="$app.previous"
  acquire
  # An update cut off between its two renames left only the build it had set aside.
  if [[ ! -d $app && -d $previous ]]; then
    mv "$previous" "$app"
    echo "put back the build that a cut-off update had set aside"
  fi
  [[ -d $app ]] || { echo "OpenUU is not installed at $app" >&2; exit 1; }
  # Left by a rollback that was cut off.
  rm -rf "$app.failed"
  [[ -d $new ]] || { echo "the zip holds no openuu.app" >&2; exit 1; }

  codesign --verify --deep --strict "$new"
  for part in '' /Contents/MacOS/openuu-hostd /Contents/MacOS/openuu-bridge-host /Contents/MacOS/openuu-helper; do
    wanted=$(codesign -d -r- "$app$part" 2>/dev/null | sed -n 's/^designated => //p') || wanted=''
    if [[ -z $wanted ]] || ! codesign --verify -R="$wanted" "$new$part" 2>/dev/null; then
      echo "the new build is signed differently from the installed one; install it by hand" >&2
      exit 1
    fi
  done
  for name in openuu openuu-hostd openuu-bridge-host openuu-helper; do
    lipo "$new/Contents/MacOS/$name" -verify_arch "$(uname -m)" || {
      echo "the build is not for this Mac's processor ($(uname -m))" >&2
      exit 1
    }
  done
  xattr -dr com.apple.quarantine "$new" 2>/dev/null || true

  rm -rf "$app.new"
  [[ ! -e $app.new ]] || {
    echo "could not remove what an earlier update left beside $app" >&2
    exit 1
  }
  staged="$app.new"
  ditto "$new" "$staged"
}

stop() {
  local quiet=0
  # The background service is allowed 20 seconds to end. Both have to stay away for a while: an app
  # that is still being opened comes up late, and brings the service back with it.
  for _ in $(seq 125); do
    [[ -z $loaded ]] || launchctl bootout "$domain/$label" 2>/dev/null || true
    pkill -x openuu || true
    if pgrep -x openuu >/dev/null || pgrep -x openuu-hostd >/dev/null; then
      quiet=0
    else
      quiet=$((quiet + 1))
      ((quiet < 10)) || return 0
    fi
    sleep 0.2
  done
  echo "OpenUU did not quit" >&2
  return 1
}

start() {
  local failed=0
  if [[ -n $loaded ]]; then
    failed=1
    # A service that was switched off while it ran would refuse to start again.
    launchctl enable "$domain/$label" 2>/dev/null || true
    # launchd refuses a job until the one before it has ended.
    for _ in $(seq 70); do
      # The app may have loaded it itself by now.
      if launchctl bootstrap "$domain" "$plist" 2>/dev/null ||
        { launchctl print "$domain/$label" >/dev/null 2>&1 && pgrep -x openuu-hostd >/dev/null; }; then
        failed=0
        break
      fi
      sleep 0.3
    done
  fi
  # Not waited for: a LaunchServices that hangs must not hold up the swap, or keep the lock.
  if [[ -n $open_it ]]; then open "$app" >/dev/null 2>&1 </dev/null 9>&- & fi
  return "$failed"
}

# The service's answer also holds the pairing code, so none of this is ever printed.
ask() {
  local op
  for op in service_status network_status; do
    printf '{"op":"%s"}\n' "$op" |
      nc -U -w 3 "$HOME/Library/Application Support/openuu/hostd.sock" 2>/dev/null || true
  done
}

# What works now has to work afterwards. A few looks, as a service that just started or is
# connecting again says less than it can, and more while it has not answered at all.
baseline() {
  local look
  for look in $(seq 15); do
    before+=$(ask)
    [[ $before == *'"online":true'* && $before == *'"relay":"connected"'* ]] && return 0
    if ((look >= 5)) && [[ $before == *'"screen_recording":'* ]]; then return 0; fi
    sleep 1
  done
}

stays_open() {
  [[ -n $open_it ]] || return 0
  for _ in $(seq 20); do
    pgrep -x openuu >/dev/null && break
    sleep 0.5
  done
  sleep 3
  pgrep -x openuu >/dev/null || { echo "the new build does not stay open" >&2; return 1; }
}

healthy() {
  if [[ -z $loaded ]]; then
    stays_open
    return
  fi
  local now what worse='an answer'
  for _ in $(seq 40); do
    now=$(ask)
    # The service's own answer, not only the network's.
    if [[ $now == *'"screen_recording":'* ]]; then
      worse=
      # What worked before the update must work after it.
      for what in '"screen_recording":true' '"accessibility":true' '"online":true' '"relay":"connected"'; do
        if [[ $before == *"$what"* && $now != *"$what"* ]]; then worse=$what; fi
      done
      if [[ -z $worse ]]; then
        stays_open
        return
      fi
    fi
    sleep 1
  done
  echo "the new build did not come up as the old one had (missing: $worse)" >&2
  return 1
}

swap() {
  domain="gui/$(id -u)"
  if launchctl print "$domain/$label" >/dev/null 2>&1; then
    loaded=1
    baseline
  fi
  if pgrep -x openuu >/dev/null; then open_it=1; fi
  stopped=1
  stop
  rm -rf "$previous"
  [[ ! -e $previous ]] || { echo "could not remove the build kept by an earlier update" >&2; return 1; }
  mv "$app" "$previous"
  moved=1
  mv "$staged" "$app"
  start
  healthy
  committed=1
  echo "updated: $(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$app/Contents/Info.plist")"
  echo "the previous build is kept at $previous"
}

finish() {
  local status=$?
  # Once begun, putting things back is not broken off.
  trap '' INT TERM HUP PIPE
  set +e
  if [[ -n $stopped && -z $committed ]]; then
    echo "putting the previous build back"
    stop
    # A signal can come between a move and the note of it: also go by what is there.
    if [[ -n $moved ]] || [[ -d $previous && ! -d $app ]]; then
      # Set aside rather than removed: the app is never gone, even if this is cut off.
      rm -rf "$app.failed"
      mv "$app" "$app.failed" 2>/dev/null
      mv "$previous" "$app" && rm -rf "$app.failed"
    fi
    start || echo "the background service did not start again: open OpenUU there"
  fi
  rm -rf "$work" "$zip" "$staged"
  [[ ! -d $app ]] || rm -rf "$app.failed"
  echo "done $status"
}

main() {
  prepare "$1"
  # From here on its own: stopping OpenUU ends an SSH connection that goes through it.
  trap - EXIT
  (
    trap '' HUP PIPE
    loaded='' open_it='' before='' stopped='' committed='' moved=''
    trap finish EXIT
    trap 'exit 1' TERM
    # Lets this session end first.
    sleep 2
    swap
  ) >"$zip.log" 2>&1 </dev/null &
}

# Nothing has run until the last line: a connection lost on the way changes nothing.
main "$@"
REMOTE
# 255 is ssh's own failure, which the swap can bring about. It goes on regardless.
[[ $code == 0 || $code == 255 ]] || exit "$code"
echo "the new build is over there; waiting for it to take over..."

# The log ends with "done <status>".
follow="/bin/bash -c '[ -f \"\$0\" ] || exit 3; for i in \$(seq 200); do grep -q \"^done \" \"\$0\" && break; sleep 1; done; cat \"\$0\"' $remote_zip.log"
log=
for _ in $(seq 60); do
  sleep 5
  code=0
  log=$(ssh "${reach[@]}" "$@" "$follow" </dev/null 2>/dev/null) || code=$?
  [[ $code != 3 ]] || { echo "the update did not start there; nothing was changed" >&2; exit 1; }
  [[ $code == 0 && ${log##*$'\n'} == "done "* ]] && break
  log=
done
[[ -n $log ]] || {
  echo "that Mac did not say how it went; its log there is $remote_zip.log" >&2
  exit 1
}
printf '%s\n' "${log%done *}"
exit "${log##*done }"
