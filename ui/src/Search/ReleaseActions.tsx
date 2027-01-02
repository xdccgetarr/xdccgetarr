// Copied from Sonarr's InteractiveSearch/ReleaseActions.tsx (GPL-3.0-or-later),
// modified for XDCCGetarr on 2027-01-02: the grab button only (XG has no override of a
// release), marked as XG's queue and history say.
import { UseMutationResult } from '@tanstack/react-query';
import React, { useEffect } from 'react';
import { Grabbed } from 'Api/hooks';
import { PacketState } from 'Api/types';
import { IconKind, IconName } from 'Components/Icon';
import SpinnerIconButton from 'Components/Link/SpinnerIconButton';
import { icons, kinds } from 'Helpers/Props';
import { useUiSettings } from 'Settings/UI/uiSettings';
import formatDateTime from 'Utilities/Date/formatDateTime';
import translate from 'Utilities/String/translate';
import styles from './ReleaseActions.module.css';

interface ReleaseActionsProps {
  title: string;
  guid: string;
  state?: PacketState;
  grab: UseMutationResult<unknown, Error, Grabbed>;
}

function ReleaseActions({ title, guid, state, grab }: ReleaseActionsProps) {
  const { shortDateFormat, timeFormat } = useUiSettings();
  const { isPending, error, reset } = grab;
  const mark = `${state?.state} ${state?.downloaded}`;

  // the error of a press stays until XG has news of the file
  useEffect(() => {
    if (error) {
      reset();
    }
    // not when the error comes
  }, [mark]);

  const getButton = (): { name: IconName; kind: IconKind; tooltip: string } => {
    if (isPending) {
      return { name: icons.SPINNER, kind: kinds.DEFAULT, tooltip: '' };
    }

    if (error) {
      return { name: icons.DOWNLOADING, kind: kinds.DANGER, tooltip: error.message };
    }

    if (state?.state === 'queued') {
      return { name: icons.DOWNLOADING, kind: kinds.SUCCESS, tooltip: translate('AddedToDownloadQueue') };
    }

    if (state?.state === 'downloaded') {
      const date = formatDateTime(state.downloaded, shortDateFormat, timeFormat);

      return { name: icons.CHECK_CIRCLE, kind: kinds.SUCCESS, tooltip: translate('DownloadedOn', { date }) };
    }

    return { name: icons.DOWNLOAD, kind: kinds.DEFAULT, tooltip: translate('AddToDownloadQueue') };
  };

  const { name, kind, tooltip } = getButton();

  return (
    <div className={styles.actions}>
      {/* never disabled by a mark: a downloaded file can be wanted once more, and asking
          for one in the queue changes nothing */}
      <SpinnerIconButton
        className={styles.actionButton}
        name={name}
        kind={kind}
        title={tooltip}
        aria-label={`${tooltip || translate('AddToDownloadQueue')}: ${title}`}
        isSpinning={isPending}
        onPress={() => grab.mutate({ guid, title })}
      />
    </div>
  );
}

export default ReleaseActions;
