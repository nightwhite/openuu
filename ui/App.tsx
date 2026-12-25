import { mount, View } from "nsh";
import { Window } from "nsh/desktop";
import { Notice } from "./src/components/UiPrimitives";
import { AccountSecurityScreen } from "./src/screens/AccountSecurityScreen";
import { AllowedDevicesScreen } from "./src/screens/AllowedDevicesScreen";
import { AuthScreen } from "./src/screens/AuthScreen";
import { DesktopViewer } from "./src/screens/DesktopViewer";
import { DevicesScreen } from "./src/screens/DevicesScreen";
import { HostMenuScreen } from "./src/screens/HostMenuScreen";
import { MobileHud } from "./src/screens/MobileHud";
import { PairingWalletScreen } from "./src/screens/PairingWalletScreen";
import { openuuBridge, type RemoteApplicationTarget } from "./src/state/bridge";
import { remoteApplicationNotice, startRemoteApplication } from "./src/state/remoteApplication";
import { formFactor, screen } from "./src/state/sessionStore";

let remoteTarget: RemoteApplicationTarget | null = null;
try {
  remoteTarget = openuuBridge.remoteApplicationTarget();
} catch {
  remoteApplicationNotice.set("远程应用启动信息无效");
}

function Root() {
  if (remoteTarget) startRemoteApplication(remoteTarget);
  return (
    <View class="flex-1 bg-background text-foreground" style={{ flex: 1 }}>
      {() => remoteApplicationNotice() ? (
        <View style={{ padding: 12 }}><Notice>{remoteApplicationNotice()}</Notice></View>
      ) : null}
      {() => {
        const current = screen();
        if (current === "auth") return <AuthScreen />;
        if (current === "account_security") return <AccountSecurityScreen />;
        if (current === "devices") return <DevicesScreen />;
        if (current === "pairing") return <PairingWalletScreen />;
        if (current === "host") return <HostMenuScreen />;
        if (current === "trusted") return <AllowedDevicesScreen />;
        if (current === "control") {
          return formFactor() === "desktop" ? <DesktopViewer /> : <MobileHud />;
        }
        return null;
      }}
    </View>
  );
}

mount(() => (
  <Window
    id="main"
    title={remoteTarget?.appName ?? "OpenUU"}
    defaultSize={{ width: 980, height: 680 }}
    minSize={remoteTarget ? { width: 320, height: 240 } : { width: 760, height: 520 }}
  >
    {Root}
  </Window>
));
