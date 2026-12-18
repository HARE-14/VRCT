import { useI18n } from "@useI18n";
import styles from "./RightSideComponents.module.scss";
import ForegroundSvg from "@images/foreground.svg?react";
import MicSvg from "@images/mic.svg?react";
import VrSvg from "@images/mui_head_mounted_device.svg?react";
import HelpSvg from "@images/help.svg?react";

import { useStore_OpenedQuickSetting } from "@store";
import {
    useIsOscAvailable,
} from "@logics_common";

import {
    useAppearance,
    useVr,
    useOthers,
} from "@logics_configs";
import { useMainFunction } from "@logics_main";
import { OpenQuickSettingButton } from "./_buttons/OpenQuickSettingButton";
import { isVrOverlayEnabled } from "./overlayStatus";

import { generateLocalizedDocumentUrl } from "@ui_configs";

export const RightSideComponents = () => {
    const { currentUiLanguage } = useAppearance();

    return (
        <div className={styles.container}>
            <OpenForegroundQuickSetting />
            <OpenVrcMicMuteSyncQuickSetting />
            <OpenOverlayQuickSetting />
            <a
                className={styles.help_and_info_button}
                href={generateLocalizedDocumentUrl(currentUiLanguage.data).vrct_document_ui_guide_url}
                target="_blank"
                rel="noreferrer"
            >
                <HelpSvg className={styles.help_svg} />
            </a>
        </div>
    );
};

const OpenForegroundQuickSetting = () => {
    const { t } = useI18n();
    const { currentForegroundStatus, toggleForeground } = useMainFunction();

    return (
        <OpenQuickSettingButton
            Icon={ForegroundSvg}
            label={t("main_page.foreground")}
            variable={currentForegroundStatus.data}
            state={currentForegroundStatus.state}
            onClickFunction={toggleForeground}
        />
    );
};

const OpenOverlayQuickSetting = () => {
    const { t } = useI18n();
    const { updateOpenedQuickSetting } = useStore_OpenedQuickSetting();
    const vr = useVr();

    const onClickFunction = () => {
        updateOpenedQuickSetting("overlay");
    };

    return (
        <OpenQuickSettingButton
            Icon={VrSvg}
            label={t("main_page.vr_overlay")}
            variable={isVrOverlayEnabled(vr)}
            onClickFunction={onClickFunction}
        />
    );
};

const OpenVrcMicMuteSyncQuickSetting = () => {
    const { t } = useI18n();
    const { currentIsOscAvailable } = useIsOscAvailable();
    const { currentEnableVrcMicMuteSync, toggleEnableVrcMicMuteSync } = useOthers();

    const onClickFunction = () => {
        if (currentIsOscAvailable.data === false) return;
        toggleEnableVrcMicMuteSync();
    };

    return (
        <OpenQuickSettingButton
            Icon={MicSvg}
            label={t("config_page.others.vrc_mic_mute_sync.label")}
            variable={currentEnableVrcMicMuteSync.data}
            state={currentEnableVrcMicMuteSync.state}
            is_available={currentIsOscAvailable.data}
            onClickFunction={onClickFunction}
        />
    );
};
