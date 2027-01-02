/* modified for XDCCGetarr on 2026-12-20: passes the selection of the custom filters (saved searches) to the menu.
   modified for XDCCGetarr on 2027-01-01: the icon and the text of the button can be others. */
import React, { useCallback, useState } from 'react';
import { IconName } from 'Components/Icon';
import { CustomFilter, Filter } from 'Filters/Filter';
import { icons } from 'Helpers/Props';
import translate from 'Utilities/String/translate';
import FilterMenuContent from './FilterMenuContent';
import Menu from './Menu';
import ToolbarMenuButton from './ToolbarMenuButton';
import styles from './FilterMenu.module.css';

interface FilterMenuProps {
  className?: string;
  alignMenu: 'left' | 'right';
  iconName?: IconName;
  text?: string;
  isDisabled?: boolean;
  selectedFilterKey: string | number;
  selectedCustomFilterKey?: string | number;
  filters: Filter[];
  customFilters: CustomFilter[];
  buttonComponent?: React.ElementType;
  filterModalConnectorComponent?: React.ElementType;
  filterModalConnectorComponentProps?: object;
  onFilterSelect: (filter: number | string) => void;
}

function FilterMenu({
  className = styles.filterMenu,
  iconName = icons.FILTER,
  text = translate('Filter'),
  isDisabled = false,
  selectedFilterKey,
  selectedCustomFilterKey,
  filters,
  customFilters,
  buttonComponent: ButtonComponent = ToolbarMenuButton,
  filterModalConnectorComponent: FilterModalConnectorComponent,
  filterModalConnectorComponentProps,
  onFilterSelect,
  ...otherProps
}: FilterMenuProps) {
  const [isFilterModalOpen, setIsFilterModalOpen] = useState(false);

  const showCustomFilters = !!FilterModalConnectorComponent;

  const handleCustomFiltersPress = useCallback(() => {
    setIsFilterModalOpen(true);
  }, []);

  const handleFiltersModalClose = useCallback(() => {
    setIsFilterModalOpen(false);
  }, []);

  return (
    <div>
      <Menu className={className} {...otherProps}>
        <ButtonComponent
          iconName={iconName}
          showIndicator={selectedFilterKey !== 'all'}
          text={text}
          isDisabled={isDisabled}
        />

        <FilterMenuContent
          selectedFilterKey={selectedFilterKey}
          selectedCustomFilterKey={selectedCustomFilterKey}
          filters={filters}
          customFilters={customFilters}
          showCustomFilters={showCustomFilters}
          onFilterSelect={onFilterSelect}
          onCustomFiltersPress={handleCustomFiltersPress}
        />
      </Menu>

      {showCustomFilters ? (
        <FilterModalConnectorComponent
          {...filterModalConnectorComponentProps}
          isOpen={isFilterModalOpen}
          selectedFilterKey={selectedFilterKey}
          selectedCustomFilterKey={selectedCustomFilterKey}
          filters={filters}
          customFilters={customFilters}
          onFilterSelect={onFilterSelect}
          onModalClose={handleFiltersModalClose}
        />
      ) : null}
    </div>
  );
}

export default FilterMenu;
