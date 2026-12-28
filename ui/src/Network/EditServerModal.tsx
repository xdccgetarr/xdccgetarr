import React, { useState } from 'react';
import { ServerByHand, useAddServer, useUpdateServer } from 'Api/hooks';
import { Server } from 'Api/types';
import Alert from 'Components/Alert';
import FormInputHelpText from 'Components/Form/FormInputHelpText';
import FormLabel from 'Components/Form/FormLabel';
import FormRow from 'Components/Form/FormRow';
import SelectInput from 'Components/Form/SelectInput';
import TextInput from 'Components/Form/TextInput';
import Button from 'Components/Link/Button';
import SpinnerButton from 'Components/Link/SpinnerButton';
import Modal from 'Components/Modal/Modal';
import ModalBody from 'Components/Modal/ModalBody';
import ModalContent from 'Components/Modal/ModalContent';
import ModalFooter from 'Components/Modal/ModalFooter';
import ModalHeader from 'Components/Modal/ModalHeader';
import { kinds, sizes } from 'Helpers/Props';
import translate from 'Utilities/String/translate';
import styles from 'Settings/EditModal.module.css';

const ENGINES = [
  { key: '', value: 'None' },
  { key: 'xdccEu', value: 'xdcc.eu' },
  { key: 'xdccSearchCom', value: 'xdcc-search.com' },
];

interface EditServerModalContentProps {
  // the one to edit; none: a new one
  server?: Server;
  onModalClose: () => void;
}

// A server set up by hand, as Prowlarr's generic indexers. As Sonarr's modals: it closes once XG has it
function EditServerModalContent({ server, onModalClose }: EditServerModalContentProps) {
  const add = useAddServer();
  const update = useUpdateServer();
  const [name, setName] = useState(server?.name ?? '');
  const [port, setPort] = useState(server ? String(server.port) : '');
  const [channels, setChannels] = useState('');
  const [engine, setEngine] = useState(server?.engine ?? '');
  const [season, setSeason] = useState(server?.season ?? '');
  const error = add.error ?? update.error;
  const isTls = /^ircs:\/\//i.test(name.trim());
  const portNumber = Number(port.trim());
  // as the general settings: a whole number in range, or empty for the default
  const portError =
    port.trim() && !(/^\d+$/.test(port.trim()) && portNumber >= 1 && portNumber <= 65535)
      ? 'A whole number from 1 to 65535'
      : undefined;

  const reset = () => {
    if (add.isError) add.reset();
    if (update.isError) update.reset();
  };

  const handleSavePress = () => {
    if (!name.trim() || portError) {
      return;
    }

    const saved: ServerByHand = {
      name: name.trim(),
      port: port.trim() ? portNumber : undefined,
      engine,
      season: season.trim(),
    };

    if (server) {
      update.mutate({ ...saved, guid: server.guid }, { onSuccess: onModalClose });
    } else {
      add.mutate({ ...saved, channels: channels.split(/[\s,]+/).filter(Boolean) }, { onSuccess: onModalClose });
    }
  };

  return (
    <ModalContent onModalClose={onModalClose}>
      <ModalHeader subtitle={server?.name}>{server ? 'Edit Server' : 'Add Server - Generic'}</ModalHeader>

      <ModalBody className={styles.body}>
        {error ? (
          <Alert className={styles.error} kind={kinds.DANGER}>
            {error.message}
          </Alert>
        ) : null}

        <FormRow>
          <FormLabel name="name">Server</FormLabel>
          <FormInputHelpText text="The host of the network, e.g. irc.example.org; ircs://irc.example.org for TLS" />
          <TextInput
            id="name"
            name="name"
            value={name}
            autoFocus={true}
            onChange={({ value }) => {
              reset();
              setName(value);
            }}
          />
        </FormRow>

        <FormRow>
          <FormLabel name="port" hasError={!!portError}>
            Port
          </FormLabel>
          <FormInputHelpText text={`Empty for ${isTls ? '6697, the port of ircs://' : '6667, or 6697 for ircs://'}`} />
          <div>
            <TextInput
              id="port"
              name="port"
              type="number"
              min={1}
              max={65535}
              placeholder={isTls ? '6697' : '6667'}
              value={port}
              hasError={!!portError}
              onChange={({ value }) => setPort(value)}
            />
            <FormInputHelpText text={portError} isError={true} />
          </div>
        </FormRow>

        {server ? null : (
          <FormRow>
            <FormLabel name="channels">Channels</FormLabel>
            <FormInputHelpText text="e.g. #example #example-tv; more can be added later" />
            <TextInput
              id="channels"
              name="channels"
              value={channels}
              onChange={({ value }) => {
                reset();
                setChannels(value);
              }}
            />
          </FormRow>
        )}

        <FormRow>
          <FormLabel name="engine">Search Engine</FormLabel>
          <FormInputHelpText text="The website that knows what the bots of this network have" />
          <SelectInput id="engine" name="engine" value={engine} values={ENGINES} onChange={({ value }) => setEngine(value)} />
        </FormRow>

        <FormRow>
          <FormLabel name="season">Season</FormLabel>
          <FormInputHelpText text="How file names write a season: {season}x for 3x01, s{season:2}e for S03E01. Empty if you don't know" />
          <TextInput
            id="season"
            name="season"
            value={season}
            onChange={({ value }) => {
              reset();
              setSeason(value);
            }}
          />
        </FormRow>
      </ModalBody>

      <ModalFooter>
        <Button onPress={onModalClose}>{translate('Cancel')}</Button>

        <SpinnerButton isSpinning={add.isPending || update.isPending} isDisabled={!name.trim() || !!portError} onPress={handleSavePress}>
          {translate('Save')}
        </SpinnerButton>
      </ModalFooter>
    </ModalContent>
  );
}

interface EditServerModalProps extends EditServerModalContentProps {
  isOpen: boolean;
}

function EditServerModal({ isOpen, server, onModalClose }: EditServerModalProps) {
  return (
    <Modal size={sizes.MEDIUM} isOpen={isOpen} onModalClose={onModalClose}>
      <EditServerModalContent server={server} onModalClose={onModalClose} />
    </Modal>
  );
}

export default EditServerModal;
