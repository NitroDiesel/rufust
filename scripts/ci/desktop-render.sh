#!/usr/bin/env bash
# Run inside a dedicated Xvfb display without a window manager.
set -euo pipefail

binary=$(realpath "${1:?desktop binary required}")
artifacts=${2:?screenshot directory required}
mkdir -p "$artifacts"
# Expected physical sizes on each Xvfb screen. The 768px display leaves
# 680px for the client at both scales, including 544 logical pixels at 125%.
case "${3:-full}" in
    full) cases=(1:560x720 1.25:700x900 2:1120x1440) ;;
    short) cases=(1:560x400) ;;
    laptop) cases=(1:560x680 1.25:700x680) ;;
    *) echo "Unknown display profile: $3" >&2; exit 2 ;;
esac
image_command=convert
if command -v magick >/dev/null; then
    image_command=magick
fi
app_pid=
cleanup() {
    if [[ -n "$app_pid" ]]; then
        kill -TERM "$app_pid" 2>/dev/null || true
        wait "$app_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT

check_frame() {
    local name=$1
    local expected_size=$2
    local shot="$artifacts/$name.png"
    import -window "$window" "$shot"
    local actual_size
    actual_size=$("$image_command" "$shot" -format '%wx%h' info:)
    if [[ "$actual_size" != "$expected_size" ]]; then
        echo "Wrong desktop size: $shot ($actual_size, expected $expected_size)" >&2
        return 1
    fi
    # The five-pixel gutter is canvas at the top, middle, and bottom of the
    # window; only the full-width header and footer hairlines cross it.
    # A stale GLX drawable can leave black rows at either edge.
    local height point color
    height=${actual_size#*x}
    for point in "5,5" "5,$((height / 2))" "5,$((height - 5))"; do
        color=$("$image_command" "$shot" -format "%[hex:p{$point}]" info:)
        if [[ "$color" != "$canvas" ]]; then
            echo "Incomplete desktop frame: $shot (pixel $point=$color, canvas=$canvas)" >&2
            return 1
        fi
    done
}

for theme in light dark; do
    canvas=FCFCFC
    [[ "$theme" != dark ]] || canvas=0A0A0A
    for test_case in "${cases[@]}"; do
        scale=${test_case%:*}
        startup_size=${test_case#*:}
        env -u WAYLAND_DISPLAY SLINT_BACKEND=winit-gl SLINT_SCALE_FACTOR="$scale" \
            WINIT_X11_SCALE_FACTOR=1 LIBGL_ALWAYS_SOFTWARE=1 RUFUST_THEME="$theme" \
            "$binary" &
        app_pid=$!
        window=$(timeout 15s xdotool search --sync --onlyvisible --pid "$app_pid" --name '^Rufust$' | head -n 1)
        sleep 2
        check_frame "$theme-$scale-startup" "$startup_size"
        # Like upstream Rufus the dialog has a fixed size: the window manager
        # hints pin minimum and maximum to the startup size.
        hints=$(xprop -id "$window" WM_NORMAL_HINTS)
        for bound in minimum maximum; do
            if ! grep -q "program specified $bound size: ${startup_size/x/ by }" <<<"$hints"; then
                echo "Window is not fixed at $startup_size ($bound):" >&2
                echo "$hints" >&2
                exit 1
            fi
        done
        cleanup
        app_pid=
    done
done
