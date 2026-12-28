// Based on Sonarr's System/Status/MoreInfo/MoreInfo.tsx (GPL-3.0-or-later),
// modified for XDCCGetarr on 2026-12-20: only Source and Feature Requests, both on
// XDCCGetarr's GitHub.
import React from 'react';
import DescriptionList from 'Components/DescriptionList/DescriptionList';
import DescriptionListItemDescription from 'Components/DescriptionList/DescriptionListItemDescription';
import DescriptionListItemTitle from 'Components/DescriptionList/DescriptionListItemTitle';
import FieldSet from 'Components/FieldSet';
import Link from 'Components/Link/Link';

function MoreInfo() {
  return (
    <FieldSet legend="More Info">
      <DescriptionList>
        <DescriptionListItemTitle>Source</DescriptionListItemTitle>
        <DescriptionListItemDescription>
          <Link to="https://github.com/xdccgetarr/xdccgetarr/">github.com/xdccgetarr/xdccgetarr</Link>
        </DescriptionListItemDescription>

        <DescriptionListItemTitle>Feature Requests</DescriptionListItemTitle>
        <DescriptionListItemDescription>
          <Link to="https://github.com/xdccgetarr/xdccgetarr/issues">
            github.com/xdccgetarr/xdccgetarr/issues
          </Link>
        </DescriptionListItemDescription>
      </DescriptionList>
    </FieldSet>
  );
}

export default MoreInfo;
