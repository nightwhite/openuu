import { mount, View } from "nsh";
import { Window } from "nsh/desktop";
import { DesktopViewer } from "./src/screens/DesktopViewer";
import { DevicesScreen } from "./src/screens/DevicesScreen";
import { HostMenuScreen } from "./src/screens/HostMenuScreen";
import { MobileHud } from "./src/screens/MobileHud";
import { PairingWalletScreen } from "./src/screens/PairingWalletScreen";
import { formFactor, screen } from "./src/state/sessionStore";

function Root() {
  return (
    <View class="flex-1 bg-background text-foreground" style={{ flex: 1 }}>
      {() => {
        const current = screen();
        if (current === "devices") return <DevicesScreen />;
        if (current === "pairing") return <PairingWalletScreen />;
        if (current === "host") return <HostMenuScreen />;
        if (current === "control") {
          return formFactor() === "desktop" ? <DesktopViewer /> : <MobileHud />;
        }
        return null;
      }}
    </View>
  );
}

mount(() => (
  <Window id="main" title="RSDesk">
    {Root}
  </Window>
));
