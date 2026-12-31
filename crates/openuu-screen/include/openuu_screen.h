// The lossless screen codec: a host's end (src/ffi.rs) and a controller's (src/side_ffi.rs). Use a
// handle from one queue only. Times are seconds on any one steady clock.
#ifndef OPENUU_SCREEN_H
#define OPENUU_SCREEN_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct OpenuuScreen OpenuuScreen;

#define OPENUU_SCREEN_UNCHANGED 0
#define OPENUU_SCREEN_PARTIAL 1
#define OPENUU_SCREEN_COMPLETE 2
#define OPENUU_SCREEN_FAILED (-1)
#define OPENUU_SCREEN_GONE (-2)

OpenuuScreen *openuu_screen_new(uint32_t width, uint32_t height);
void openuu_screen_free(OpenuuScreen *screen);
int32_t openuu_screen_encode(OpenuuScreen *screen, const uint8_t *bgra, size_t stride, double now,
                             const uint8_t **out, size_t *out_length);
int32_t openuu_screen_heartbeat(OpenuuScreen *screen, double now, const uint8_t **out, size_t *out_length);
bool openuu_screen_ready(OpenuuScreen *screen, double now);
void openuu_screen_acked(OpenuuScreen *screen, uint32_t seq, double now);
int32_t openuu_screen_again(OpenuuScreen *screen, uint32_t first, uint32_t last, size_t index,
                            const uint8_t **out, size_t *out_length);
void openuu_screen_reset(OpenuuScreen *screen);

typedef struct OpenuuScreenSide OpenuuScreenSide;

// The first five are 1 for yes and 0 for no. The numbers count only with the yes they belong to.
typedef struct OpenuuScreenAction {
    uint8_t gave;
    uint8_t keyframe;
    uint8_t ack;
    uint8_t resend;
    uint8_t restart;
    uint32_t ack_seq;
    uint32_t resend_first;
    uint32_t resend_last;
} OpenuuScreenAction;

OpenuuScreenSide *openuu_screen_side_new(double now);
void openuu_screen_side_free(OpenuuScreenSide *side);
int32_t openuu_screen_side_message(OpenuuScreenSide *side, const uint8_t *data, size_t length);
int32_t openuu_screen_side_frame(OpenuuScreenSide *side, const uint8_t *data, size_t length);
void openuu_screen_side_video_shown(OpenuuScreenSide *side);
// After a 1 the picture counts as given. When the view could not take it, the next turn has view_lost.
int32_t openuu_screen_side_turn(OpenuuScreenSide *side, bool view_lost, bool repairs, double now,
                                OpenuuScreenAction *out);
// The picture is BGRA and holds until the handle's next use.
const uint32_t *openuu_screen_side_picture(OpenuuScreenSide *side, uint32_t *width, uint32_t *height);
// Less than 0 when nothing is due until something arrives.
double openuu_screen_side_next(OpenuuScreenSide *side, double now);

#endif
