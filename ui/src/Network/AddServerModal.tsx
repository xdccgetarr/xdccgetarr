import React, { useState } from 'react';
import { useAddServer, useNetworkDefinitions, useServers } from 'Api/hooks';
import { NetworkDefinition } from 'Api/types';
import Alert from 'Components/Alert';
import CheckInput from 'Components/Form/CheckInput';
import FormLabel from 'Components/Form/FormLabel';
import FormRow from 'Components/Form/FormRow';
import Button from 'Components/Link/Button';
import SpinnerButton from 'Components/Link/SpinnerButton';
import Modal from 'Components/Modal/Modal';
import ModalBody from 'Components/Modal/ModalBody';
import ModalContent from 'Components/Modal/ModalContent';
import ModalFooter from 'Components/Modal/ModalFooter';
import ModalHeader from 'Components/Modal/ModalHeader';
import SettingsCard from 'Components/SettingsCard/SettingsCard';
import settingsCardStyles from 'Components/SettingsCard/SettingsCard.module.css';
import SettingsCardStatus from 'Components/SettingsCard/SettingsCardStatus';
import { kinds, sizes } from 'Helpers/Props';
import editModalStyles from 'Settings/EditModal.module.css';
import translate from 'Utilities/String/translate';
import EditServerModal from './EditServerModal';
import { definitionOf, searchOf } from './NetworksPage';

interface PickedNetworkProps {
  definition: NetworkDefinition;
  onModalClose: () => void;
}

// The channels of a network from the list, all ticked
function PickedNetwork({ definition, onModalClose }: PickedNetworkProps) {
  const add = useAddServer();
  const [unticked, setUnticked] = useState<string[]>([]);
  const channels = definition.channels.filter((name) => !unticked.includes(name));

  return (
    <ModalContent onModalClose={onModalClose}>
      <ModalHeader subtitle={definition.name}>Add Server</ModalHeader>

      <ModalBody className={editModalStyles.body}>
        {add.error ? (
          <Alert className={editModalStyles.error} kind={kinds.DANGER}>
            {add.error.message}
          </Alert>
        ) : null}

        {definition.channels.map((name) => (
          <FormRow key={name}>
            <FormLabel name={name}>{name}</FormLabel>
            <CheckInput
              id={name}
              name={name}
              value={!unticked.includes(name)}
              onChange={({ value }) =>
                setUnticked((names) => (value ? names.filter((other) => other !== name) : [...names, name]))
              }
            />
          </FormRow>
        ))}
      </ModalBody>

      <ModalFooter>
        <Button onPress={onModalClose}>{translate('Cancel')}</Button>

        <SpinnerButton
          isSpinning={add.isPending}
          isDisabled={channels.length === 0}
          onPress={() => add.mutate({ definition: definition.id, channels }, { onSuccess: onModalClose })}
        >
          {translate('Save')}
        </SpinnerButton>
      </ModalFooter>
    </ModalContent>
  );
}

interface AddServerModalProps {
  isOpen: boolean;
  onModalClose: () => void;
}

// As Prowlarr's Add Indexer: the networks that XG knows and Generic, one of them opens its form
function AddServerModal({ isOpen, onModalClose }: AddServerModalProps) {
  const { data, error } = useNetworkDefinitions();
  const servers = useServers();
  const [chosen, setChosen] = useState<NetworkDefinition | 'generic' | null>(null);
  const definitions = data ?? [];
  const added = (servers.data ?? []).map((server) => definitionOf(server, definitions));
  const left = definitions.filter((definition) => !added.includes(definition));

  const close = () => {
    setChosen(null);
    onModalClose();
  };

  if (chosen === 'generic') {
    return <EditServerModal isOpen={isOpen} onModalClose={close} />;
  }

  return (
    <Modal size={sizes.MEDIUM} isOpen={isOpen} onModalClose={close}>
      {chosen ? (
        <PickedNetwork definition={chosen} onModalClose={close} />
      ) : (
        <ModalContent onModalClose={close}>
          <ModalHeader>Add Server</ModalHeader>

          <ModalBody>
            {error ? <Alert kind={kinds.DANGER}>Unable to load the networks: {error.message}</Alert> : null}

            <div className={settingsCardStyles.grid}>
              <SettingsCard name="Generic" aria-label="Add Generic" onPress={() => setChosen('generic')}>
                <SettingsCardStatus dot="muted" segments={['Any other network, set up by hand']} />
              </SettingsCard>

              {left.map((definition) => (
                <SettingsCard
                  key={definition.id}
                  name={definition.name}
                  aria-label={`Add ${definition.name}`}
                  onPress={() => setChosen(definition)}
                >
                  <SettingsCardStatus dot="muted" segments={[definition.host, searchOf(definition)]} />
                </SettingsCard>
              ))}
            </div>
          </ModalBody>

          <ModalFooter>
            <Button onPress={close}>{translate('Close')}</Button>
          </ModalFooter>
        </ModalContent>
      )}
    </Modal>
  );
}

export default AddServerModal;
