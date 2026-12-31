#ifndef OPENUU_SCREEN_BRIDGE_H
#define OPENUU_SCREEN_BRIDGE_H
#include "../../../../crates/openuu-screen/include/openuu_screen.h"

// The header has no version numbers. These are `openuu_screen::EXCHANGE` and `openuu_screen::CHANNEL_EXCHANGE`; they
// must move with those, and scripts/verify-ios-build.sh fails when they differ.
#define OPENUU_SCREEN_EXCHANGE 2
#define OPENUU_SCREEN_CHANNEL_EXCHANGE 3
#endif
